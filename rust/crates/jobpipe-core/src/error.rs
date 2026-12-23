//! Errors of the foundation (`domain/errors.py`).

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0} is not allowed")]
    InvalidTransition(String),
    #[error("{0}")]
    StaleState(String),
    #[error("{0} not found")]
    NotFound(String),
    #[error("kill switch is on")]
    Paused,
    #[error("schema: {0}")]
    Schema(String),
    #[error("config: {0}")]
    Config(String),
    #[error("invalid value: {0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, Error>;
