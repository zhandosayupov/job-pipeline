//! Typed view of `applications.data_json` (`services/app_data.py`). Only the keys that were in the row or were set since
//! are written back, and unknown keys (old rows, the fields retention keeps) are left as they are.

use jobpipe_core::pyjson::dumps;
use jobpipe_core::{Error, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppData(pub Map<String, Value>);

macro_rules! fields {
    ($($(#[$doc:meta])* $name:ident, $set:ident: $kind:ident;)*) => {
        impl AppData {
            $(fields!(@ $(#[$doc])* $name $set $kind);)*
        }
        /// Every declared key.
        pub const KEYS: &[&str] = &[$(stringify!($name)),*];
    };
    (@ $(#[$doc:meta])* $name:ident $set:ident flag) => {
        $(#[$doc])*
        pub fn $name(&self) -> bool { self.0.get(stringify!($name)).and_then(Value::as_bool).unwrap_or(false) }
        pub fn $set(&mut self, v: bool) { self.0.insert(stringify!($name).into(), v.into()); }
    };
    (@ $(#[$doc:meta])* $name:ident $set:ident count) => {
        $(#[$doc])*
        pub fn $name(&self) -> i64 { self.0.get(stringify!($name)).and_then(Value::as_i64).unwrap_or(0) }
        pub fn $set(&mut self, v: i64) { self.0.insert(stringify!($name).into(), v.into()); }
    };
    (@ $(#[$doc:meta])* $name:ident $set:ident text) => {
        $(#[$doc])*
        pub fn $name(&self) -> Option<&str> { self.0.get(stringify!($name)).and_then(Value::as_str) }
        pub fn $set(&mut self, v: Option<&str>) { self.0.insert(stringify!($name).into(), v.into()); }
    };
    (@ $(#[$doc:meta])* $name:ident $set:ident list) => {
        $(#[$doc])*
        pub fn $name(&self) -> Vec<&str> {
            let items = self.0.get(stringify!($name)).and_then(Value::as_array);
            items.into_iter().flatten().filter_map(Value::as_str).collect()
        }
        pub fn $set(&mut self, v: Vec<String>) { self.0.insert(stringify!($name).into(), v.into()); }
    };
    (@ $(#[$doc:meta])* $name:ident $set:ident object) => {
        $(#[$doc])*
        /// `Null` when it is not set.
        pub fn $name(&self) -> &Value { self.0.get(stringify!($name)).unwrap_or(&Value::Null) }
        pub fn $set(&mut self, v: Value) { self.0.insert(stringify!($name).into(), v); }
    };
}

fields! {
    /// The owner submits it (a protected company, or «Черновик»).
    manual, set_manual: flag;
    approved_cv, set_approved_cv: flag;
    auto_approved, set_auto_approved: flag;
    /// tex / pdf / letter / plan -> path
    artifacts, set_artifacts: object;
    notes, set_notes: list;
    /// What the truth gate found.
    blocked, set_blocked: list;
    blocked_notified, set_blocked_notified: flag;
    tailored_at, set_tailored_at: text;
    platform, set_platform: text;
    attempt, set_attempt: count;
    manual_notified, set_manual_notified: flag;
    /// The resolved form: manifest, hash, unanswered, ...
    form, set_form: object;
    /// `{"route": ..., "reasons": [...]}`
    decision, set_decision: object;
    screenshots, set_screenshots: list;
    deferred_until, set_deferred_until: text;
    dry_run_done, set_dry_run_done: flag;
    captcha_retries, set_captcha_retries: count;
    login_retries, set_login_retries: count;
    unknown_retries, set_unknown_retries: count;
    submit_attempt, set_submit_attempt: count;
    changed_refills, set_changed_refills: count;
    /// Daily requeues after a failure (3 tries, then the owner).
    requeues, set_requeues: count;
    /// 3 tries failed: the owner submits it or drops it (/pending).
    owner_manual, set_owner_manual: flag;
    /// /pending «Позже»: sorts after the others.
    later_at, set_later_at: text;
}

impl AppData {
    pub fn from_json(raw: &str) -> Result<Self> {
        serde_json::from_str(if raw.is_empty() { "{}" } else { raw })
            .map(Self)
            .map_err(|e| Error::Invalid(format!("application data: {e}")))
    }

    pub fn to_json(&self) -> String {
        dumps(&self.0)
    }

    /// One path of `artifacts`; an empty one counts as none.
    pub fn artifact(&self, kind: &str) -> Option<&str> {
        self.artifacts()[kind].as_str().filter(|p| !p.is_empty())
    }

    /// Back to the default and off the disk.
    pub fn clear(&mut self, keys: &[&str]) {
        for k in keys {
            debug_assert!(KEYS.contains(k), "no field {k}");
            self.0.remove(*k);
        }
    }
}

pub fn load(conn: &Connection, app_id: &str) -> Result<AppData> {
    let raw: Option<String> = conn
        .query_row("SELECT data_json FROM applications WHERE id = ?", [app_id], |r| {
            r.get(0)
        })
        .optional()?;
    AppData::from_json(&raw.ok_or_else(|| Error::NotFound(app_id.to_owned()))?)
}

pub fn save(conn: &Connection, app_id: &str, data: &AppData) -> Result<()> {
    conn.execute(
        "UPDATE applications SET data_json = ? WHERE id = ?",
        params![data.to_json(), app_id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_was_there_or_set_is_written() {
        let mut d = AppData::from_json(r#"{"title": "x", "attempt": 2, "platform": null}"#).unwrap();
        assert_eq!((d.attempt(), d.platform(), d.requeues()), (2, None, 0));
        assert!(d.artifact("pdf").is_none() && d.notes().is_empty() && d.form().is_null());
        d.set_requeues(1);
        d.clear(&["attempt", "manual"]);
        assert_eq!(d.to_json(), r#"{"platform": null, "requeues": 1, "title": "x"}"#);
        assert!(AppData::from_json("[]").is_err());
    }
}
