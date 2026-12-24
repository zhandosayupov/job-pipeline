//! Shared foundation of the Rust rewrite (ADR 0049). Each module names the Python module it mirrors; both
//! versions write the same rows to the same SQLite database.

pub mod clock;
pub mod config;
pub mod control;
pub mod db;
pub mod error;
pub mod events;
pub mod http;
pub mod log;
pub mod notifier;
pub mod pyjson;
pub mod pystr;
pub mod pyyaml;
pub mod queue;
pub mod robots;
pub mod states;

pub use error::{Error, Result};
