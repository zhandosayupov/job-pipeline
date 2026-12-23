//! The Telegram Bot API (`adapters/notifier/telegram.py`). The token is a part of the URL, so no error names the URL.

use std::hash::{BuildHasher, Hasher, RandomState};
use std::sync::LazyLock;
use std::time::Duration;

use serde_json::{Value, json};

use super::{Buttons, Edited, Notifier, keyboard};
use crate::http::{Request, Response, Transport};
use crate::log;
use crate::pystr::{PyRegex, head};

const MAX_LEN: usize = 4000; // Telegram's limit is 4096 characters
const TIMEOUT: Duration = Duration::from_secs(15);

pub struct Telegram<'a> {
    pub transport: &'a dyn Transport,
    pub token: String,
    pub chat_id: i64,
    pub sleep: fn(Duration),
}

/// Why a call gave no result.
enum Refused {
    /// Telegram's own words.
    Said(String),
    /// No answer, or one that is not Telegram's.
    NoAnswer,
}

fn answer(r: &mut Response) -> Option<Value> {
    serde_json::from_str(&r.text(1 << 20).ok()?).ok()
}

impl Telegram<'_> {
    fn url(&self, method: &str) -> String {
        format!("https://api.telegram.org/bot{}/{method}", self.token) // never logged
    }

    fn call(&self, method: &str, body: &Value) -> Result<Value, Refused> {
        let request = Request {
            url: &self.url(method),
            body: Some(body),
            headers: &[],
            timeout: TIMEOUT,
            follow_redirects: false,
        };
        let data = match self.transport.send(&request) {
            Ok(mut r) => answer(&mut r).ok_or_else(|| "not JSON".to_owned()),
            Err(e) => Err(e),
        };
        let data = data.map_err(|e| {
            let about = json!({"method": method, "error": e});
            log::error("notifier", "telegram call failed", about);
            Refused::NoAnswer
        })?;
        if data["ok"] == json!(true) {
            return Ok(data["result"].clone());
        }
        let why = data["description"].as_str().unwrap_or("");
        if why.contains("message is not modified") {
            return Ok(Value::Null); // the same text again: nothing to change, not a failure
        }
        let about = json!({"method": method, "error": head(why, 200)});
        log::warning("notifier", "telegram call refused", about);
        Err(Refused::Said(why.to_owned()))
    }

    fn message(&self, text: &str, buttons: &Buttons) -> Value {
        json!({"chat_id": self.chat_id, "text": head(text, MAX_LEN), "disable_web_page_preview": true,
               "reply_markup": keyboard(buttons)})
    }

    fn upload(&self, path: &str, caption: &str) -> Result<u16, String> {
        let file = std::fs::read(path).map_err(|e| format!("file: {}", e.kind()))?;
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let fields = [
            ("chat_id", self.chat_id.to_string()),
            ("caption", head(caption, 1000).to_owned()),
        ];
        let (content_type, body) = multipart(&fields, "document", name, &file);
        let request = Request {
            url: &self.url("sendDocument"),
            body: None,
            headers: &[],
            timeout: Duration::from_secs(60),
            follow_redirects: false,
        };
        Ok(self.transport.send_raw(&request, &content_type, &body)?.status)
    }
}

/// A form with one file under `field`, for [`Transport::send_raw`]: its content type and its bytes.
pub fn multipart(fields: &[(&str, String)], field: &str, name: &str, file: &[u8]) -> (String, Vec<u8>) {
    let boundary = format!("jobpipe{:016x}", RandomState::new().build_hasher().finish());
    let mut out = Vec::with_capacity(file.len() + 1024);
    for (key, value) in fields {
        let part =
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{key}\"\r\n\r\n{value}\r\n");
        out.extend(part.as_bytes());
    }
    let name = name.replace('"', "%22").replace('\r', "%0D").replace('\n', "%0A");
    let kind = match name.rsplit_once('.').map_or("", |(_, ext)| ext) {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        _ => "application/octet-stream",
    };
    let part = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{name}\"\r\n\
         Content-Type: {kind}\r\n\r\n"
    );
    out.extend(part.as_bytes());
    out.extend(file);
    out.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), out)
}

impl Notifier for Telegram<'_> {
    fn send_card(&self, text: &str, silent: bool, buttons: &Buttons) -> bool {
        let mut text = text.to_owned();
        if text.chars().count() > MAX_LEN {
            text = format!("{}\n…(обрезано)", head(&text, MAX_LEN - 20));
        }
        let mut body = json!({"chat_id": self.chat_id, "text": text, "disable_web_page_preview": true,
                              "disable_notification": silent});
        if !buttons.is_empty() {
            body["reply_markup"] = keyboard(buttons);
        }
        let request = Request {
            url: &self.url("sendMessage"),
            body: Some(&body),
            headers: &[],
            timeout: TIMEOUT,
            follow_redirects: false,
        };
        let mut error = String::new();
        for attempt in 0..3u32 {
            let mut wait = 2.0 * f64::from(attempt + 1);
            match self.transport.send(&request) {
                Err(e) => error = e,
                Ok(r) if r.status == 200 => return true,
                Ok(mut r) => {
                    error = format!("HTTP {}", r.status);
                    let answer = answer(&mut r).unwrap_or_default();
                    if r.status == 429 {
                        wait = answer["parameters"]["retry_after"].as_f64().unwrap_or(wait);
                    } else if r.status < 500 {
                        let why = head(answer["description"].as_str().unwrap_or(""), 200);
                        error = format!("{error}: {why}");
                        break;
                    }
                }
            }
            if attempt < 2 {
                (self.sleep)(Duration::from_secs_f64(wait.clamp(0.0, 30.0)));
            }
        }
        log::error("notifier", "telegram send failed", json!({"error": error}));
        false
    }

    /// One attempt, and one more when the network or the server failed.
    fn send_file(&self, path: &str, caption: &str) -> bool {
        let mut error = String::new();
        for attempt in 0..2 {
            match self.upload(path, caption) {
                Ok(200) => return true,
                Ok(status) => {
                    error = format!("HTTP {status}");
                    if status < 500 {
                        break;
                    }
                }
                Err(e) => error = e,
            }
            if attempt == 0 {
                (self.sleep)(Duration::from_secs(3));
            }
        }
        log::error("notifier", "telegram file send failed", json!({"error": error}));
        false
    }

    fn can_edit(&self) -> bool {
        true
    }

    fn post(&self, text: &str, silent: bool, buttons: &Buttons) -> Option<i64> {
        let mut body = self.message(text, buttons);
        body["disable_notification"] = silent.into();
        self.call("sendMessage", &body).ok()?["message_id"].as_i64()
    }

    fn edit(&self, message_id: i64, text: &str, buttons: &Buttons) -> Edited {
        static GONE: LazyLock<PyRegex> = LazyLock::new(|| {
            let words = r"message to edit not found|message can.t be edited|MESSAGE_ID_INVALID";
            PyRegex::new(words, true).expect("a valid pattern")
        });
        let mut body = self.message(text, buttons);
        body["message_id"] = message_id.into();
        match self.call("editMessageText", &body) {
            Ok(_) => Edited::Done,
            Err(Refused::Said(why)) if GONE.is_match(&why) => Edited::Gone,
            Err(_) => Edited::Later,
        }
    }

    fn pin(&self, message_id: i64) -> bool {
        let body = json!({"chat_id": self.chat_id, "message_id": message_id, "disable_notification": true});
        self.call("pinChatMessage", &body).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::FakeTransport;

    fn telegram(t: &FakeTransport) -> Telegram<'_> {
        Telegram {
            transport: t,
            token: "T".into(),
            chat_id: 42,
            sleep: |_| {},
        }
    }

    fn body(t: &FakeTransport, n: usize) -> Value {
        serde_json::from_str(&t.seen.borrow()[n]).unwrap()
    }

    #[test]
    fn telegram_retries_only_what_may_pass() {
        let ok = FakeTransport::default().on("/botT/sendMessage", 200, "", b"{}");
        assert!(telegram(&ok).send("hi", true));
        let sent = body(&ok, 0);
        assert_eq!(
            (&sent["chat_id"], &sent["disable_notification"]),
            (&json!(42), &json!(true))
        );
        assert!(sent.get("reply_markup").is_none());
        for (status, tries) in [(400, 1), (429, 3), (502, 3)] {
            let t = FakeTransport::default().on("sendMessage", status, "", b"{}");
            assert!(!telegram(&t).send("hi", false));
            assert_eq!(t.seen.borrow().len(), tries, "HTTP {status}");
        }
    }

    #[test]
    fn a_long_message_is_cut() {
        let t = FakeTransport::default().on("sendMessage", 200, "", b"{}");
        telegram(&t).send(&"я".repeat(5000), false);
        let sent = body(&t, 0)["text"].as_str().unwrap().to_owned();
        assert!(sent.chars().count() <= MAX_LEN && sent.ends_with("я\n…(обрезано)"));
    }

    #[test]
    fn an_edit_tells_unchanged_from_gone_from_later() {
        let ends = |status, answer: &str| {
            let t = FakeTransport::default().on("editMessageText", status, "", answer.as_bytes());
            telegram(&t).edit(5, "x", &Buttons::new())
        };
        let said = |why: &str| json!({"ok": false, "description": why}).to_string();
        assert_eq!(ends(200, r#"{"ok": true, "result": {}}"#), Edited::Done);
        assert_eq!(
            ends(400, &said("Bad Request: message is not modified: same")),
            Edited::Done
        );
        assert_eq!(
            ends(400, &said("Bad Request: message to edit not found")),
            Edited::Gone
        );
        assert_eq!(ends(400, &said("message can't be edited")), Edited::Gone);
        assert_eq!(
            ends(429, &said("Too Many Requests: retry after 5")),
            Edited::Later
        );
        assert_eq!(ends(502, "<html>"), Edited::Later);
        let t = FakeTransport::default();
        t.set("edit", Err("timeout"));
        assert_eq!(telegram(&t).edit(5, "x", &Buttons::new()), Edited::Later);
    }

    #[test]
    fn a_posted_message_has_an_id_and_can_be_pinned() {
        let t = FakeTransport::default()
            .on(
                "sendMessage",
                200,
                "",
                br#"{"ok": true, "result": {"message_id": 7}}"#,
            )
            .on("pinChatMessage", 200, "", br#"{"ok": true, "result": true}"#);
        let buttons = vec![vec![("a".to_owned(), "b".to_owned())]];
        assert_eq!(telegram(&t).post("x", true, &buttons), Some(7));
        assert!(telegram(&t).pin(7));
        let sent = body(&t, 0);
        assert_eq!(
            sent["reply_markup"],
            json!({"inline_keyboard": [[{"text": "a", "callback_data": "b"}]]})
        );
        assert_eq!(body(&t, 1)["message_id"], 7);
        let refused = FakeTransport::default().on("", 403, "", br#"{"ok": false}"#);
        assert_eq!(telegram(&refused).post("x", true, &buttons), None);
        assert!(!telegram(&refused).pin(7));
    }

    #[test]
    fn a_file_goes_as_a_form_and_is_tried_twice() {
        let path = std::env::temp_dir().join(format!("jobpipe-send-{}.pdf", std::process::id()));
        std::fs::write(&path, b"%PDF-body").unwrap();
        let path = path.to_str().unwrap().to_owned();
        let name = path.rsplit(['/', '\\']).next().unwrap();
        let t = FakeTransport::default().on("/botT/sendDocument", 200, "", b"{}");
        assert!(telegram(&t).send_file(&path, &"ю".repeat(1001)));
        let seen = t.seen.borrow()[0].clone();
        let (kind, form) = seen.split_once('\n').unwrap();
        let boundary = kind.strip_prefix("multipart/form-data; boundary=").unwrap();
        let caption = "ю".repeat(1000);
        assert_eq!(
            form,
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"chat_id\"\r\n\r\n42\r\n\
                 --{boundary}\r\nContent-Disposition: form-data; name=\"caption\"\r\n\r\n{caption}\r\n\
                 --{boundary}\r\nContent-Disposition: form-data; name=\"document\"; filename=\"{name}\"\r\n\
                 Content-Type: application/pdf\r\n\r\n%PDF-body\r\n--{boundary}--\r\n"
            )
        );
        for (status, tries) in [(400, 1), (429, 1), (502, 2)] {
            let t = FakeTransport::default().on("sendDocument", status, "", b"{}");
            assert!(!telegram(&t).send_file(&path, ""));
            assert_eq!(t.seen.borrow().len(), tries, "HTTP {status}");
        }
        std::fs::remove_file(&path).unwrap();
        assert!(!telegram(&t).send_file(&path, ""), "no such file");
    }
}
