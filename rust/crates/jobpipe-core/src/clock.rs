//! Time helpers (`clock.py`). Stored timestamps are UTC ISO-8601 text in one fixed format, so they compare
//! correctly as text (ADR 0002). Python and Rust must write exactly the same format.

use std::sync::Mutex;

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ZonedDateTime};

use crate::{Error, Result};

pub trait Clock {
    fn now(&self) -> Timestamp;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }
}

/// Deterministic clock for tests.
pub struct FakeClock(Mutex<Timestamp>);

impl FakeClock {
    pub fn new(start: &str) -> Self {
        Self(Mutex::new(start.parse().expect("a valid timestamp")))
    }

    pub fn advance(&self, seconds: i64) {
        let mut t = self.0.lock().expect("clock lock");
        *t += SignedDuration::from_secs(seconds);
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Timestamp {
        *self.0.lock().expect("clock lock")
    }
}

/// `2026-12-23T04:05:06.000007Z`: always six fraction digits.
pub fn iso(t: Timestamp) -> String {
    let secs = t.strftime("%Y-%m-%dT%H:%M:%S");
    format!("{secs}.{:06}Z", t.subsec_nanosecond().unsigned_abs() / 1000)
}

/// `t` moved by some seconds; a negative number moves it back.
pub fn shift(t: Timestamp, seconds: f64) -> Timestamp {
    t + SignedDuration::from_secs_f64(seconds)
}

/// The same moment for comparing with file times.
pub fn system_time(t: Timestamp) -> std::time::SystemTime {
    let millis = u64::try_from(t.as_millisecond()).unwrap_or(0);
    std::time::UNIX_EPOCH + std::time::Duration::from_millis(millis)
}

/// The start of the day that holds `t` in a time zone.
pub fn day_start(t: Timestamp, tz: &str) -> Result<Timestamp> {
    Ok(local(t, tz)?
        .start_of_day()
        .map_err(|e| Error::Invalid(e.to_string()))?
        .timestamp())
}

/// `t` on the wall clock of a time zone.
pub fn local(t: Timestamp, tz: &str) -> Result<ZonedDateTime> {
    let zone = TimeZone::get(tz).map_err(|_| Error::Config(format!("unknown time zone {tz:?}")))?;
    Ok(t.to_zoned_datetime(zone))
}

/// Hours from `then` (a stored timestamp) to `now`.
pub fn hours_since(then: &str, now: Timestamp) -> Result<f64> {
    Ok(now.duration_since(parse_iso(then)?).as_secs_f64() / 3600.0)
}

pub fn parse_iso(s: &str) -> Result<Timestamp> {
    s.parse()
        .map_err(|_| Error::Invalid(format!("not a timestamp: {s:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_has_a_fixed_width() {
        let t = parse_iso("2026-12-23T04:05:06.000007Z").unwrap();
        assert_eq!(iso(t), "2026-12-23T04:05:06.000007Z");
        assert_eq!(
            iso(parse_iso("2026-01-01T00:00:00Z").unwrap()),
            "2026-01-01T00:00:00.000000Z"
        );
    }
}
