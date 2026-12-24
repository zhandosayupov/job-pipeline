//! What is sent on the owner's behalf is built here, from the knowledge base only, behind the gates (ADR 0016).

pub mod app_data;
pub mod apply;
pub mod cards;
pub mod dashboard;
pub mod derive;
pub mod forms;
pub mod funnel;
pub mod kb;
pub mod kb_extract;
pub mod limits;
pub mod live;
pub mod pending;
pub mod policy;
pub mod protect;
pub mod questions;
pub mod render;
pub mod setbacks;
pub mod status;
pub mod tailor;
pub mod truth;

use jobpipe_core::pystr::PyRegex;

type Rx = std::sync::LazyLock<PyRegex>;

fn rx(pattern: &str) -> PyRegex {
    PyRegex::new(pattern, true).expect("a valid built-in pattern")
}

fn rx_case(pattern: &str) -> PyRegex {
    PyRegex::new(pattern, false).expect("a valid built-in pattern")
}
