//! A normalised vacancy as every source returns it (`domain/job.py`). Unknown values are None, never guessed.

use serde_json::{Map, Value};

#[derive(Debug, Clone, Default)]
pub struct Posting {
    pub source: String,
    pub kind: String,
    pub source_job_id: String,
    pub company: String,
    pub title: String,
    pub url: String,
    pub description: String,
    pub location: Option<String>,
    pub country: Option<String>,
    pub remote: Option<String>,
    pub posted_at: Option<String>,
    pub salary_text: Option<String>,
    pub extra: Map<String, Value>,
    /// Raw HTML of the description, turned into text only when the posting is new.
    pub description_html: Option<String>,
}

impl Posting {
    pub fn id(&self) -> String {
        format!("{}:{}", self.source, self.source_job_id)
    }
}

/// Dedupe: the lower rank wins.
pub fn kind_rank(kind: &str) -> u8 {
    match kind {
        "ats" => 0,
        "aggregator" => 1,
        "community" => 2,
        _ => 9,
    }
}
