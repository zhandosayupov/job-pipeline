//! JSON log lines on stderr with secrets, e-mails and phone numbers masked (`logging_setup.py`, ADR 0015).

use std::sync::OnceLock;

use fancy_regex::Regex;
use serde_json::{Value, json};

use crate::clock::{Clock, SystemClock};

pub struct Redactor {
    secrets: Vec<String>,
    email: Regex,
    phone: Regex,
}

impl Redactor {
    pub fn new(secrets: impl IntoIterator<Item = String>) -> Self {
        let mut secrets: Vec<String> = secrets.into_iter().filter(|s| s.chars().count() >= 6).collect();
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len())); // a secret containing another is masked whole
        Self {
            secrets,
            email: Regex::new(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}").expect("a valid pattern"),
            phone: Regex::new(
                r"(?<![\w+])\+\d[\d\s\-()]{7,}\d|(?<!\w)8[\s\-(]*\d{3}[\s\-)]*\d{3}[\s\-]\d{2}[\s\-]\d{2}(?!\d)",
            )
            .expect("a valid pattern"),
        }
    }

    pub fn redact(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for s in &self.secrets {
            text = text.replace(s, "[secret]");
        }
        let text = self.email.replace_all(&text, "[email]");
        self.phone.replace_all(&text, "[phone]").into_owned()
    }
}

struct Logger {
    redactor: Redactor,
    level: u8,
}

static LOGGER: OnceLock<Logger> = OnceLock::new();

fn rank(level: &str) -> u8 {
    match level {
        "DEBUG" => 10,
        "INFO" => 20,
        "WARNING" => 30,
        _ => 40,
    }
}

/// Call once at start. Before it nothing is written: a line without the redactor could leak a secret.
pub fn setup(level: &str, secrets: impl IntoIterator<Item = String>) {
    let _ = LOGGER.set(Logger {
        redactor: Redactor::new(secrets),
        level: rank(level),
    });
}

fn write(level: &str, logger: &str, msg: &str, data: Value) {
    let Some(l) = LOGGER.get().filter(|l| rank(level) >= l.level) else {
        return;
    };
    let now = SystemClock.now();
    let ts = format!(
        "{}.{:03}+00:00",
        now.strftime("%Y-%m-%dT%H:%M:%S"),
        now.subsec_nanosecond().unsigned_abs() / 1_000_000
    );
    let line =
        json!({"ts": ts, "level": level, "logger": format!("jobpipe_rs.{logger}"), "msg": msg, "data": data});
    eprintln!("{}", l.redactor.redact(&line.to_string()));
}

pub fn info(logger: &str, msg: &str, data: Value) {
    write("INFO", logger, msg, data);
}

pub fn warning(logger: &str, msg: &str, data: Value) {
    write("WARNING", logger, msg, data);
}

pub fn error(logger: &str, msg: &str, data: Value) {
    write("ERROR", logger, msg, data);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn personal_data_and_secrets_are_masked() {
        let r = Redactor::new(["hunter22".to_owned(), "short".to_owned()]);
        let phone = ["+7 701", "000 00 00"].join(" ");
        let text = format!("key hunter22, mail someone@example.com, call {phone}, short 12345");
        assert_eq!(
            r.redact(&text),
            "key [secret], mail [email], call [phone], short 12345"
        );
    }
}
