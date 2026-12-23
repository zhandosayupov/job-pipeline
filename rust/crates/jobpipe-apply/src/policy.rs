//! Autonomy decisions (`services/policy.py`, ADR 0016). Pure functions over config: the caller gathers the facts, this
//! decides. An application is submitted automatically only when every check passes; any failed one means a card for the
//! owner, or stops it. Messages to people default to a card.

use std::collections::BTreeSet;

use jobpipe_core::config::{AnswerMode, Level, Policy, SimilarRoles, UnknownCountry};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    /// L2: submit now, report afterwards.
    Submit,
    /// L1: an approval card with the screenshot and the manifest.
    Ask,
    /// Fill and report, never submit.
    DryRun,
    /// The daily cap is reached: try again tomorrow.
    Defer,
    /// Must not happen at all: the truth gate failed, or it was applied to already.
    Block,
}

impl Route {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Submit => "submit",
            Self::Ask => "ask",
            Self::DryRun => "dry_run",
            Self::Defer => "defer",
            Self::Block => "block",
        }
    }
}

/// No `Default` on purpose: a fact left out must not read as a passed check.
#[derive(Debug, Clone)]
pub struct ApplyFacts {
    pub platform: String,
    pub protected: bool,
    pub dry_run: bool,
    pub paused: bool,
    /// The idempotency key of (company, vacancy) exists.
    pub already_applied: bool,
    /// Every claim in the CV, the letter and the answers matched a fact.
    pub truth_ok: bool,
    /// Required form fields with no answer in the KB.
    pub unanswered_questions: usize,
    /// Another application to the same company.
    pub similar_role_warning: bool,
    pub applied_today: i64,
    /// Topics of the form's questions, and those of them that have an answer the owner approved.
    pub topics_asked: BTreeSet<String>,
    pub topics_preapproved: BTreeSet<String>,
    /// ISO 3166-1 alpha-2; None: unknown.
    pub job_country: Option<String>,
    pub posting_salary_known: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub route: Route,
    pub reasons: Vec<String>,
}

fn decision(route: Route, reason: impl Into<String>) -> Decision {
    Decision {
        route,
        reasons: vec![reason.into()],
    }
}

/// Whether `country` (any case) is in a list from the policy.
pub(crate) fn listed(countries: &[String], country: &str) -> bool {
    let country = country.to_uppercase();
    countries.iter().any(|c| c.to_uppercase() == country)
}

/// Whether to ask for visa sponsorship in `country`. None: the country is unknown, and the question goes to the owner,
/// unless the policy says that an unknown country needs it.
pub fn needs_sponsorship(policy: &Policy, country: Option<&str>) -> Option<bool> {
    match country.filter(|c| !c.is_empty()) {
        Some(c) => Some(!listed(&policy.work_authorized_countries, c)),
        None => (policy.visa_when_country_unknown == UnknownCountry::NeedsSponsorship).then_some(true),
    }
}

/// How the policy answers a topic, before asking whether the topic is a sensitive one.
pub(crate) fn mode_of(policy: &Policy, topic: &str) -> AnswerMode {
    let modes = &policy.sensitive_answers;
    *modes
        .get(topic)
        .or_else(|| modes.get("default"))
        .unwrap_or(&AnswerMode::Preapproved)
}

fn sensitive<'a>(policy: &Policy, topics: &'a BTreeSet<String>) -> impl Iterator<Item = &'a str> {
    topics
        .iter()
        .filter(|t| policy.sensitive_topics.contains(t))
        .map(String::as_str)
}

/// The sensitive form topics this application cannot answer on its own, with the reason.
pub fn sensitive_blockers(policy: &Policy, f: &ApplyFacts) -> Vec<String> {
    let country = f.job_country.as_deref();
    let reason = |topic: &str| {
        let answered = f.topics_preapproved.contains(topic);
        match mode_of(policy, topic) {
            AnswerMode::Ask => Some("always asks you"),
            AnswerMode::WorkAuthorization if !answered && needs_sponsorship(policy, country).is_none() => {
                Some("job country unknown")
            }
            AnswerMode::PostingRange if !f.posting_salary_known => Some("no salary range in the posting"),
            AnswerMode::SalaryRule
                if !f.posting_salary_known
                    && listed(&policy.salary_market_countries, country.unwrap_or("")) =>
            {
                Some("no salary range in the posting (market country)")
            }
            AnswerMode::Preapproved if !answered => Some("no pre-approved answer in kb/answers.yaml"),
            _ => None,
        }
    };
    sensitive(policy, &f.topics_asked)
        .filter_map(|t| reason(t).map(|r| format!("{t}: {r}")))
        .collect()
}

fn level(policy: &Policy, action: &str) -> Level {
    policy.autonomy.get(action).copied().unwrap_or(Level::L1)
}

/// The only way an application may be submitted without the owner.
pub fn decide_apply(policy: &Policy, f: &ApplyFacts) -> Decision {
    if f.already_applied {
        return decision(Route::Block, "already applied to this vacancy");
    }
    if !f.truth_ok {
        return decision(Route::Block, "truth gate: a claim has no matching fact");
    }
    if f.paused {
        return decision(Route::Defer, "kill switch is on");
    }
    if let Some(cap) = policy
        .daily_caps
        .get(&f.platform)
        .filter(|c| f.applied_today >= **c)
    {
        return decision(Route::Defer, format!("daily cap {cap} reached on {}", f.platform));
    }
    if f.dry_run {
        return decision(Route::DryRun, format!("dry run is on for {}", f.platform));
    }

    let mut reasons = Vec::new();
    if f.protected {
        reasons.push("protected company: never automatic".to_owned());
    }
    if f.unanswered_questions > 0 {
        reasons.push(format!(
            "{} question(s) without an answer in the KB",
            f.unanswered_questions
        ));
    }
    let blockers = sensitive_blockers(policy, f);
    if !blockers.is_empty() {
        reasons.push(format!("sensitive question(s): {}", blockers.join("; ")));
    }
    if f.similar_role_warning && policy.similar_roles == SimilarRoles::Ask {
        reasons.push("already applied to a similar role at this company".to_owned());
    }
    let level = level(policy, "apply");
    if level != Level::L2 {
        reasons.push(format!("apply autonomy is {level:?}"));
    }
    let route = if reasons.is_empty() {
        Route::Submit
    } else {
        Route::Ask
    };
    Decision { route, reasons }
}

/// Outbound messages (replies, e-mail drafts). Sensitive topics always need the owner's Approve.
pub fn decide_message(policy: &Policy, action: &str, topics: &BTreeSet<String>) -> Decision {
    let sensitive: Vec<&str> = sensitive(policy, topics).collect();
    if !sensitive.is_empty() {
        return decision(Route::Ask, format!("sensitive: {}", sensitive.join(", ")));
    }
    match level(policy, action) {
        Level::L2 => Decision {
            route: Route::Submit,
            reasons: Vec::new(),
        },
        level => decision(Route::Ask, format!("{action} autonomy is {level:?}")),
    }
}
