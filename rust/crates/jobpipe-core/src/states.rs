//! State machines (`domain/states.py`). `tests/test_rust_golden.py` keeps both tables equal.

use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entity {
    Job,
    Application,
    Conversation,
}

type Edges = &'static [(&'static str, &'static [&'static str])];

/// Every state, with the states it may move to. An empty list is a terminal state.
const JOB: Edges = &[
    ("discovered", &["prefiltered", "dropped", "closed"]),
    ("prefiltered", &["labeled", "dropped", "closed"]),
    ("dropped", &["prefiltered", "closed"]),
    ("labeled", &["shortlisted", "skipped", "closed"]),
    ("shortlisted", &["skipped", "closed"]),
    ("skipped", &["shortlisted", "closed"]),
    ("closed", &[]),
];

const APPLICATION: Edges = &[
    ("draft", &["tailoring", "withdrawn"]),
    ("tailoring", &["ready", "draft", "withdrawn"]),
    ("ready", &["filling", "tailoring", "withdrawn"]),
    (
        "filling",
        &[
            "submitting",
            "awaiting_approval",
            "apply_failed",
            "ready",
            "withdrawn",
        ],
    ),
    (
        "awaiting_approval",
        &["submitting", "tailoring", "ready", "withdrawn"],
    ),
    (
        "submitting",
        &[
            "applied",
            "apply_failed",
            "submit_unknown",
            "awaiting_approval",
            "withdrawn",
        ],
    ),
    ("submit_unknown", &["applied", "apply_failed", "withdrawn"]),
    ("apply_failed", &["filling", "applied", "withdrawn"]),
    ("applied", &["replied", "rejected", "ghosted", "withdrawn"]),
    ("ghosted", &["replied", "rejected", "withdrawn"]),
    ("replied", &["screening", "interview", "rejected", "withdrawn"]),
    ("screening", &["interview", "rejected", "ghosted", "withdrawn"]),
    ("interview", &["offer", "rejected", "ghosted", "withdrawn"]),
    ("offer", &[]),
    ("rejected", &[]),
    ("withdrawn", &[]),
];

const CONVERSATION: Edges = &[
    ("new", &["triaged"]),
    ("triaged", &["draft_ready", "waiting"]),
    ("draft_ready", &["triaged", "approved"]),
    ("approved", &["sent"]),
    ("sent", &["waiting"]),
    ("waiting", &["new"]),
];

/// The job states tagged `not_ok` (ADR 0017), sorted: filtered out or over, the owner has nothing to do.
pub const JOB_NOT_OK: [&str; 3] = ["closed", "dropped", "skipped"];

impl Entity {
    pub const ALL: [Entity; 3] = [Entity::Job, Entity::Application, Entity::Conversation];

    pub fn name(self) -> &'static str {
        match self {
            Entity::Job => "job",
            Entity::Application => "application",
            Entity::Conversation => "conversation",
        }
    }

    pub fn table(self) -> &'static str {
        match self {
            Entity::Job => "jobs",
            Entity::Application => "applications",
            Entity::Conversation => "conversations",
        }
    }

    pub fn initial(self) -> &'static str {
        match self {
            Entity::Job => "discovered",
            Entity::Application => "draft",
            Entity::Conversation => "new",
        }
    }

    /// The states tagged `needs_human` (ADR 0017): the owner approves, answers, decides or shows up.
    pub fn needs_human(self) -> &'static [&'static str] {
        match self {
            Entity::Job => &[], // a protected one on the shortlist also waits for him
            Entity::Application => &[
                "apply_failed",
                "awaiting_approval",
                "interview",
                "offer",
                "replied",
                "screening",
                "submit_unknown",
            ],
            Entity::Conversation => &["draft_ready"],
        }
    }

    pub fn edges(self) -> Edges {
        match self {
            Entity::Job => JOB,
            Entity::Application => APPLICATION,
            Entity::Conversation => CONVERSATION,
        }
    }

    pub fn targets(self, state: &str) -> Option<&'static [&'static str]> {
        self.edges().iter().find(|(s, _)| *s == state).map(|(_, t)| *t)
    }

    pub fn is_terminal(self, state: &str) -> bool {
        self.targets(state).is_some_and(<[_]>::is_empty)
    }

    /// The states nothing leads out of, sorted.
    pub fn terminal(self) -> Vec<&'static str> {
        let mut out: Vec<_> = self
            .edges()
            .iter()
            .filter(|(_, t)| t.is_empty())
            .map(|(s, _)| *s)
            .collect();
        out.sort_unstable();
        out
    }

    pub fn check(self, from: &str, to: &str) -> Result<()> {
        let targets = self.targets(from).ok_or_else(|| {
            Error::InvalidTransition(format!("{}: unknown state {from:?}: this", self.name()))
        })?;
        if targets.contains(&to) {
            Ok(())
        } else {
            Err(Error::InvalidTransition(format!(
                "{}: {from} -> {to}",
                self.name()
            )))
        }
    }
}
