//! A message as every inbox channel returns it (`domain/message.py`).

use sha1::{Digest, Sha1};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct InMessage {
    /// gmail, telegram, whatsapp or hh
    pub channel: String,
    /// The Message-ID header, or "<chat id>:<message id>".
    pub ext_id: String,
    /// ISO-8601 UTC
    pub ts: String,
    /// An e-mail address, or "@username" / "tg:<user id>".
    pub from_addr: String,
    pub from_name: String,
    pub to: Vec<String>,
    pub subject: String,
    /// Plain text without the quoted history.
    pub text: String,
    /// (href, anchor text) of the HTML part
    pub links: Vec<(String, String)>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    /// Gmail's thread id or the Telegram chat id, when the channel gives one.
    pub thread_key: Option<String>,
    /// True for the owner's own message.
    pub outgoing: bool,
    /// text/calendar parts
    pub invites: Vec<String>,
    /// Sent by a machine: Auto-Submitted, Precedence: bulk, List-Id.
    pub auto: bool,
}

impl InMessage {
    pub fn id(&self) -> String {
        let digest = Sha1::digest(self.ext_id.as_bytes());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        format!("{}:{}", self.channel, &hex[..20])
    }

    pub fn domain(&self) -> String {
        self.from_addr
            .rsplit_once('@')
            .map_or(String::new(), |(_, d)| d.to_lowercase())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_id_is_the_one_python_stores() {
        let m = InMessage {
            channel: "gmail".into(),
            ext_id: "abc".into(),
            from_addr: "a@X.example".into(),
            ..InMessage::default()
        };
        assert_eq!(m.id(), "gmail:a9993e364706816aba3e");
        assert_eq!(m.domain(), "x.example");
    }
}
