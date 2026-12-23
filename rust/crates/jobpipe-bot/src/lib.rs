//! The resident process that will replace `bot/app.py` and `api/worker.py`. Only its plumbing so far: the HTTP server
//! the laptop worker talks to and the Telegram polling. No async runtime: a few threads that mostly wait.

pub mod http;
pub mod poll;
