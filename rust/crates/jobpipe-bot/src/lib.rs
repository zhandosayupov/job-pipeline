//! The resident process that will replace `bot/app.py` and `api/worker.py`. So far: the HTTP server, the
//! API the laptop worker calls, and the Telegram polling. No async runtime: a few threads that mostly wait.

pub mod http;
pub mod poll;
pub mod worker;
