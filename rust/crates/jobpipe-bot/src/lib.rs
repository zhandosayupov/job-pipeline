//! The resident process: the owner's Telegram bot and the API the laptop worker talks to (`bot/app.py`,
//! `api/worker.py`). No async runtime: a few threads that mostly wait.

pub mod dispatch;
pub mod http;
pub mod poll;
pub mod run;
pub mod service;
pub mod worker;
