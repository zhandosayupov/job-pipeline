//! Messages to the owner (`ports/notifier.py`, `adapters/notifier/telegram.py`, `services/mute.py`; ADR 0013, 0037).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::log;

pub mod mute;
mod telegram;

pub use mute::{Quiet, is_muted};
pub use telegram::{Telegram, multipart};

/// Rows of (label, callback data).
pub type Buttons = Vec<Vec<(String, String)>>;

/// How the edit of a message ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edited {
    /// The message holds the new text (or already held it).
    Done,
    /// Deleted or not found: a new message is needed.
    Gone,
    /// A passing failure (a rate limit, the network): the message is kept, try again later.
    Later,
}

pub trait Notifier {
    /// True when the message was delivered, or held by the mute mode.
    fn send(&self, text: &str, silent: bool) -> bool {
        self.send_card(text, silent, &Buttons::new())
    }

    /// The same with buttons under the message.
    fn send_card(&self, text: &str, silent: bool, buttons: &Buttons) -> bool;

    /// Sends a document (a CV, a screenshot).
    fn send_file(&self, _path: &str, _caption: &str) -> bool {
        false
    }

    /// Whether `post`, `edit` and `pin` work here: without them there is no pinned dashboard.
    fn can_edit(&self) -> bool {
        false
    }

    /// Sends a message that is edited later, and returns its id.
    fn post(&self, _text: &str, _silent: bool, _buttons: &Buttons) -> Option<i64> {
        None
    }

    fn edit(&self, _message_id: i64, _text: &str, _buttons: &Buttons) -> Edited {
        Edited::Later
    }

    fn pin(&self, _message_id: i64) -> bool {
        false
    }
}

pub fn keyboard(buttons: &Buttons) -> Value {
    let row = |r: &Vec<(String, String)>| -> Value {
        r.iter()
            .map(|(text, data)| json!({"text": text, "callback_data": data}))
            .collect()
    };
    json!({"inline_keyboard": buttons.iter().map(row).collect::<Value>()})
}

/// When Telegram is not configured: the log says a message was not sent, never what it said.
pub struct LogOnly;

impl Notifier for LogOnly {
    fn send_card(&self, text: &str, _: bool, _: &Buttons) -> bool {
        log::warning(
            "notifier",
            "notification (telegram not configured)",
            json!({"chars": text.chars().count()}),
        );
        false
    }

    fn send_file(&self, path: &str, _: &str) -> bool {
        let data = json!({"path": path});
        log::warning("notifier", "file not sent (telegram not configured)", data);
        false
    }
}

/// Keeps what was sent, for tests.
#[derive(Default)]
pub struct Recording {
    pub messages: RefCell<Vec<String>>,
    pub buttons: RefCell<Vec<Buttons>>,
    /// (path, caption)
    pub files: RefCell<Vec<(String, String)>>,
    /// The messages of `post` by id, from 1000 up, as last edited.
    pub posted: RefCell<BTreeMap<i64, (String, Buttons)>>,
    pub pinned: RefCell<Vec<i64>>,
    /// Every edit ends this way; None: as if Telegram took it.
    pub edit_ends: Cell<Option<Edited>>,
}

impl Notifier for Recording {
    fn send_card(&self, text: &str, _: bool, buttons: &Buttons) -> bool {
        self.messages.borrow_mut().push(text.to_owned());
        self.buttons.borrow_mut().push(buttons.clone());
        true
    }

    fn send_file(&self, path: &str, caption: &str) -> bool {
        self.files
            .borrow_mut()
            .push((path.to_owned(), caption.to_owned()));
        true
    }

    fn can_edit(&self) -> bool {
        true
    }

    fn post(&self, text: &str, _: bool, buttons: &Buttons) -> Option<i64> {
        let mut posted = self.posted.borrow_mut();
        let id = 1000 + posted.len() as i64;
        posted.insert(id, (text.to_owned(), buttons.clone()));
        Some(id)
    }

    fn edit(&self, message_id: i64, text: &str, buttons: &Buttons) -> Edited {
        if let Some(end) = self.edit_ends.get() {
            return end;
        }
        let mut posted = self.posted.borrow_mut();
        let Some(message) = posted.get_mut(&message_id) else {
            return Edited::Gone;
        };
        *message = (text.to_owned(), buttons.clone());
        Edited::Done
    }

    fn pin(&self, message_id: i64) -> bool {
        self.pinned.borrow_mut().push(message_id);
        true
    }
}
