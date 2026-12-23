//! Time helpers (`clock.py`). Stored timestamps are UTC ISO-8601 text in one fixed format, so they compare
//! correctly as text (ADR 0002). Python and Rust must write exactly the same format.

use std::sync::Mutex;

use jiff::{SignedDuration, Timestamp};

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
