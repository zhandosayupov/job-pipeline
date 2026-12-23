//! Configuration (`config/settings.py`): the YAML files in `$JOBPIPE_HOME/config` plus secrets.env. Only the parts the
//! ported commands use.
//!
//! Unknown keys are refused, as in Python.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::http::HttpCfg;
use crate::{Error, Result};

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TelegramCfg {
    pub owner_id: Option<i64>,
    pub token_env: String,
}

impl Default for TelegramCfg {
    fn default() -> Self {
        Self {
            owner_id: None,
            token_env: "TELEGRAM_BOT_TOKEN".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TaskTypeCfg {
    pub max_attempts: i64,
    pub backoff_base_s: f64,
    pub backoff_cap_s: f64,
}

impl Default for TaskTypeCfg {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            backoff_base_s: 30.0,
            backoff_cap_s: 3600.0,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QueueCfg {
    pub lease_seconds: i64,
    pub max_reclaims: i64,
    pub default: TaskTypeCfg,
    pub types: HashMap<String, TaskTypeCfg>,
}

impl Default for QueueCfg {
    fn default() -> Self {
        Self {
            lease_seconds: 600,
            max_reclaims: 3,
            default: TaskTypeCfg::default(),
            types: HashMap::new(),
        }
    }
}

impl QueueCfg {
    pub fn for_type(&self, kind: &str) -> &TaskTypeCfg {
        self.types.get(kind).unwrap_or(&self.default)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RunnerCfg {
    pub max_seconds: i64,
    pub hard_timeout_s: i64,
    pub kill_grace_s: f64,
}

impl Default for RunnerCfg {
    fn default() -> Self {
        Self {
            max_seconds: 240,
            hard_timeout_s: 300,
            kill_grace_s: 8.0,
        }
    }
}

/// Days after which old rows are deleted or compacted (ADR 0018).
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetentionCfg {
    pub tasks_done_days: i64,
    pub tasks_dead_days: i64,
    pub runs_days: i64,
    pub llm_calls_days: i64,
    pub events_days: i64,
    pub jobs_compact_days: i64,
    pub applications_compact_days: i64,
    pub side_effects_compact_days: i64,
    pub messages_compact_days: i64,
    pub screenshots_days: i64,
    pub keep_fields: HashMap<String, Vec<String>>,
}

impl Default for RetentionCfg {
    fn default() -> Self {
        let keep = |fields: &[&str]| fields.iter().map(|f| (*f).to_owned()).collect();
        Self {
            tasks_done_days: 7,
            tasks_dead_days: 30,
            runs_days: 14,
            llm_calls_days: 35,
            events_days: 60,
            jobs_compact_days: 30,
            applications_compact_days: 180,
            side_effects_compact_days: 90,
            messages_compact_days: 120,
            screenshots_days: 14,
            keep_fields: HashMap::from([
                (
                    "job".into(),
                    keep(&["company", "title", "url", "fingerprint", "source"]),
                ),
                (
                    "application".into(),
                    keep(&["company", "title", "url", "platform"]),
                ),
            ]),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BackupCfg {
    pub keep: usize,
    pub upload_cmd: Option<Vec<String>>,
}

impl Default for BackupCfg {
    fn default() -> Self {
        Self {
            keep: 7,
            upload_cmd: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LabelCfg {
    pub batch_size: usize,
    pub max_jobs_per_run: usize,
    pub daily_max_jobs: i64,
    pub shortlist_threshold: i64,
    pub alert_threshold: i64,
    pub todo_min_score: i64,
    pub protected_min_score: i64,
    pub max_cards_per_run: usize,
    pub senior_tracks: Option<Vec<String>>,
    pub min_legal: Option<i64>,
    pub profile: String,
}

impl Default for LabelCfg {
    fn default() -> Self {
        Self {
            batch_size: 10,
            max_jobs_per_run: 200,
            daily_max_jobs: 600,
            shortlist_threshold: 60,
            alert_threshold: 80,
            todo_min_score: 60,
            protected_min_score: 35,
            max_cards_per_run: 10,
            senior_tracks: None,
            min_legal: None,
            profile: "Software engineer, about 3 years of C++ and backend experience. Prefers low-latency, trading, \
                      search, infrastructure and distributed-systems roles."
                .into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SelfcheckCfg {
    pub ping_url: Option<String>,
    pub task_overdue_min: i64,
    pub worker_stale_hours: f64,
    pub source_stale_hours: f64,
    /// Hours since the last finished `run <command>`.
    pub max_age_hours: Ordered<f64>,
}

impl Default for SelfcheckCfg {
    fn default() -> Self {
        let ages = [
            ("queue", 0.5),
            ("collect", 10.0),
            ("label", 10.0),
            ("tailor", 10.0),
            ("inbox", 10.0),
            ("digest", 26.0),
            ("retention", 26.0),
            ("backup", 26.0),
        ];
        Self {
            ping_url: None,
            task_overdue_min: 30,
            worker_stale_hours: 24.0,
            source_stale_hours: 30.0,
            max_age_hours: Ordered(ages.map(|(k, v)| (k.to_owned(), v)).to_vec()),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TailorCfg {
    /// Drafts per `run tailor`.
    pub per_run: usize,
    /// Whether the LLM picks the CV bullets; if not, they are ranked by overlap with the job.
    pub llm_plan: bool,
}

impl Default for TailorCfg {
    fn default() -> Self {
        Self {
            per_run: 10,
            llm_plan: true,
        }
    }
}

/// Where the bot listens: /healthz, the worker API and the Mini App.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ListenCfg {
    pub host: String,
    pub port: u16,
}

impl Default for ListenCfg {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".into(),
            port: 8080,
        }
    }
}

/// Gmail over IMAP (ADR 0010) and recruiter messages from the Telegram userbot.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InboxCfg {
    /// The mailbox to read; by default the e-mail in kb/profile.yaml.
    pub gmail_user: Option<String>,
    pub imap_host: String,
    /// The first run reads this far back, never the whole mailbox.
    pub first_run_days: i64,
    pub max_per_run: usize,
    pub body_chars: usize,
    pub ghosted_after_days: i64,
    /// Senders whose mail is a job alert, matched on the address or domain.
    pub alert_senders: Vec<String>,
    /// Domains of hiring platforms: their mail is always job-related.
    pub ats_domains: Vec<String>,
    pub ignore_senders: Vec<String>,
}

impl Default for InboxCfg {
    fn default() -> Self {
        let list = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect();
        Self {
            gmail_user: None,
            imap_host: "imap.gmail.com".into(),
            first_run_days: 14,
            max_per_run: 200,
            body_chars: 6000,
            ghosted_after_days: 21,
            alert_senders: list(&["hh.kz", "hh.ru", "jobalerts-noreply@linkedin.com"]),
            ats_domains: list(&[
                "greenhouse.io",
                "greenhouse-mail.io",
                "lever.co",
                "hire.lever.co",
                "ashbyhq.com",
                "workablemail.com",
                "smartrecruiters.com",
                "myworkday.com",
                "hh.kz",
                "hh.ru",
                "linkedin.com",
                "teamtailor.com",
                "recruitee.com",
                "breezy.hr",
                "jobvite.com",
                "icims.com",
            ]),
            ignore_senders: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub timezone: String,
    pub telegram: TelegramCfg,
    pub queue: QueueCfg,
    pub runner: RunnerCfg,
    pub retention: RetentionCfg,
    pub backup: BackupCfg,
    pub label: LabelCfg,
    pub tailor: TailorCfg,
    pub http: ListenCfg,
    pub inbox: InboxCfg,
    pub selfcheck: SelfcheckCfg,
    pub log_level: String,
}

impl Settings {
    fn check(self) -> Result<Self> {
        let (lease, hard, max) = (
            self.queue.lease_seconds,
            self.runner.hard_timeout_s,
            self.runner.max_seconds,
        );
        if lease <= hard {
            return Err(Error::Config(format!(
                "settings.yaml: queue.lease_seconds ({lease}) must exceed runner.hard_timeout_s ({hard}), or running \
                 tasks get reclaimed"
            )));
        }
        if max >= hard {
            return Err(Error::Config(
                "settings.yaml: runner.max_seconds must be below runner.hard_timeout_s".into(),
            ));
        }
        if self.label.batch_size == 0 {
            return Err(Error::Config(
                "settings.yaml: label.batch_size must not be 0".into(),
            ));
        }
        Ok(self)
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            timezone: "Asia/Almaty".into(),
            telegram: TelegramCfg::default(),
            queue: QueueCfg::default(),
            runner: RunnerCfg::default(),
            retention: RetentionCfg::default(),
            backup: BackupCfg::default(),
            label: LabelCfg::default(),
            tailor: TailorCfg::default(),
            http: ListenCfg::default(),
            inbox: InboxCfg::default(),
            selfcheck: SelfcheckCfg::default(),
            log_level: "INFO".into(),
        }
    }
}

/// L0: tell the owner. L1: a draft and the owner's Approve. L2: act, then report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
pub enum Level {
    L0,
    L1,
    L2,
}

/// How a form answers a sensitive topic (ADR 0016).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerMode {
    /// Always an approval card.
    Ask,
    /// The verbatim entry of kb/answers.yaml, else a card.
    Preapproved,
    /// From the salary range the employer published, else a card.
    PostingRange,
    /// From `work_authorized_countries` and the job's country; an unknown country is a card.
    WorkAuthorization,
    /// The owner's floor, or the posting's upper bound when it is higher.
    SalaryRule,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownCountry {
    Ask,
    NeedsSponsorship,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SimilarRoles {
    Ask,
    Allow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Interrupted {
    Ask,
    Retry,
}

/// At most `max` applications in `days`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompanyCap {
    pub max: i64,
    pub days: i64,
}

impl Default for CompanyCap {
    fn default() -> Self {
        Self { max: 0, days: 180 }
    }
}

/// Autonomy per action (ADR 0016). The reasons for the numbers stand in `config/settings.py: PolicyCfg`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    /// `apply`, `reply`, `email_draft`.
    pub autonomy: HashMap<String, Level>,
    /// Applications per platform per day; the rest waits for tomorrow.
    pub daily_caps: HashMap<String, i64>,
    /// By company name in lower case; `default` is for every other company.
    pub company_caps: HashMap<String, CompanyCap>,
    /// Messages touching these never go out without Approve, whatever the level.
    pub sensitive_topics: Vec<String>,
    /// How a form answers each sensitive topic; `default` is for the topics not named.
    pub sensitive_answers: HashMap<String, AnswerMode>,
    pub work_authorized_countries: Vec<String>,
    /// Experience the KB does not hold: `ask` leaves it to the owner, `no` answers No (ADR 0033).
    pub absent_experience: String,
    pub question_llm_max_fails: i64,
    pub salary_floor_usd_year: i64,
    /// Here only the posting's upper bound is used; without a range the owner is asked.
    pub salary_market_countries: Vec<String>,
    /// The answer instead of the floor for a job in this country whose posting names no salary, as written (ADR 0058).
    pub salary_by_country: HashMap<String, String>,
    pub auto_approve_min_score: Option<i64>,
    pub auto_approve_per_run: usize,
    pub visa_when_country_unknown: UnknownCountry,
    pub similar_roles: SimilarRoles,
    pub interrupted_submits: Interrupted,
    /// A site where this many applications in a row failed for the same reason of its own waits a day (ADR 0052).
    pub pause_site_after_failures: Option<i64>,
    pub approval_cards: bool,
    pub l2_min_clean_approvals: i64,
    pub require_cv_approval: bool,
    pub apply_platforms: Vec<String>,
}

impl Default for Policy {
    fn default() -> Self {
        let list = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect();
        let cap = |name: &str, max, days| (name.to_owned(), CompanyCap { max, days });
        let answer = |topic: &str, mode| (topic.to_owned(), mode);
        Self {
            autonomy: HashMap::from([
                ("apply".into(), Level::L2),
                ("reply".into(), Level::L1),
                ("email_draft".into(), Level::L1),
            ]),
            daily_caps: [
                ("hh", 20),
                ("greenhouse", 10),
                ("lever", 10),
                ("ashby", 10),
                ("generic", 10),
            ]
            .map(|(k, v)| (k.to_owned(), v))
            .into(),
            company_caps: HashMap::from([
                cap("openai", 5, 180),
                cap("ramp", 2, 60),
                cap("anthropic", 5, 180),
                cap("default", 5, 180),
            ]),
            sensitive_topics: list(&[
                "compensation",
                "start_date",
                "notice_period",
                "visa",
                "citizenship",
                "reason_for_leaving",
                "references",
                "interview_scheduling",
                "offer",
            ]),
            sensitive_answers: HashMap::from([
                answer("compensation", AnswerMode::Ask),
                answer("visa", AnswerMode::WorkAuthorization),
                answer("citizenship", AnswerMode::WorkAuthorization),
                answer("default", AnswerMode::Preapproved),
            ]),
            work_authorized_countries: list(&["KZ", "AM", "KG", "BY", "RU"]),
            absent_experience: "ask".into(),
            question_llm_max_fails: 2,
            salary_floor_usd_year: 200_000,
            salary_market_countries: list(&["KZ"]),
            salary_by_country: HashMap::new(),
            auto_approve_min_score: None,
            auto_approve_per_run: 10,
            visa_when_country_unknown: UnknownCountry::Ask,
            similar_roles: SimilarRoles::Ask,
            interrupted_submits: Interrupted::Ask,
            pause_site_after_failures: Some(5),
            approval_cards: true,
            l2_min_clean_approvals: 20,
            require_cv_approval: true,
            apply_platforms: list(&["greenhouse", "lever", "ashby", "hh", "generic", "email"]),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SourceCfg {
    pub enabled: bool,
    pub tier: Option<i64>,
    /// Which version of jobpipe collects this source (ADR 0050).
    pub engine: Engine,
    pub params: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    #[default]
    Python,
    Rust,
}

/// A mapping in the order of the file.
#[derive(Debug, Clone)]
pub struct Ordered<V>(pub Vec<(String, V)>);

impl<V> Default for Ordered<V> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<V> Ordered<V> {
    pub fn get(&self, name: &str) -> Option<&V> {
        self.0.iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }
}

/// With two copies of a job, the source that comes first keeps it.
pub type SourceList = Ordered<SourceCfg>;

impl<'de, V: DeserializeOwned> Deserialize<'de> for Ordered<V> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        use serde::de::Error as _;
        let map = serde_yaml_ng::Mapping::deserialize(d)?;
        let row = |(name, value)| {
            let name = String::deserialize(name).map_err(D::Error::custom)?;
            let value = V::deserialize(value).map_err(|e| D::Error::custom(format!("{name}: {e}")))?;
            Ok((name, value))
        };
        map.into_iter()
            .map(row)
            .collect::<std::result::Result<_, _>>()
            .map(Self)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SourcesHttp {
    pub user_agent: String,
    pub min_interval_s: f64,
    pub host_intervals: HashMap<String, f64>,
    pub timeout_s: f64,
    pub respect_robots: bool,
}

impl Default for SourcesHttp {
    fn default() -> Self {
        Self {
            user_agent: "jobpipe/0.1 (+https://github.com/zhandosayupov/job-pipeline)".into(),
            min_interval_s: 1.0,
            host_intervals: HashMap::from([("www.arbeitnow.com".into(), 3.0)]),
            timeout_s: 30.0,
            respect_robots: true,
        }
    }
}

impl SourcesHttp {
    pub fn http_cfg(&self) -> Result<HttpCfg> {
        let secs = |s: f64| {
            Duration::try_from_secs_f64(s).map_err(|e| Error::Config(format!("sources.yaml: http: {e}")))
        };
        Ok(HttpCfg {
            user_agent: self.user_agent.clone(),
            min_interval: secs(self.min_interval_s)?,
            host_intervals: self
                .host_intervals
                .iter()
                .map(|(h, s)| Ok((h.clone(), secs(*s)?)))
                .collect::<Result<_>>()?,
            timeout: secs(self.timeout_s)?,
            respect_robots: self.respect_robots,
            retries: 2,
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Sources {
    pub sources: SourceList,
    pub http: SourcesHttp,
    pub health_alert_after: usize,
    pub digest_max_items: usize,
}

impl Default for Sources {
    fn default() -> Self {
        Self {
            sources: SourceList::default(),
            http: SourcesHttp::default(),
            health_alert_after: 3,
            digest_max_items: 40,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Company {
    pub name: String,
    #[serde(deserialize_with = "known_ats")]
    pub ats: String,
    pub token: String,
    #[serde(default)]
    pub priority: Option<i64>,
    #[serde(default = "yes")]
    pub enabled: bool,
}

/// A typo is an error, not a company that is never looked at.
fn known_ats<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    let ats = String::deserialize(d)?;
    if ["greenhouse", "ashby", "lever", "workable"].contains(&ats.as_str()) {
        return Ok(ats);
    }
    Err(serde::de::Error::custom(format!("unknown ats {ats:?}")))
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Companies {
    pub companies: Vec<Company>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Filters {
    pub title_include: Vec<String>,
    pub title_exclude: Vec<String>,
    pub title_exclude_exceptions: Vec<String>,
    pub text_exclude: Vec<String>,
    pub onsite_excluded_locations: Vec<String>,
    pub max_required_years: Option<i64>,
    pub years_exceptions: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtectedEntry {
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub domains: Vec<String>,
    #[serde(default)]
    pub ats_tokens: Vec<String>,
    #[serde(default = "manual")]
    pub reason: String,
    #[serde(default)]
    pub until: Option<String>,
}

fn manual() -> String {
    "manual".into()
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Protected {
    pub companies: Vec<ProtectedEntry>,
}

// --- llm.yaml --------------------------------------------------------------------------------------------------

/// One model of a provider. Limits left empty fall back to the provider's.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlmModel {
    pub id: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(flatten)]
    pub limits: Limits,
    #[serde(default)]
    pub timeout_s: Option<f64>,
}

/// Requests and tokens per minute and per day.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Limits {
    pub rpm: Option<i64>,
    pub rpd: Option<i64>,
    pub tpm: Option<i64>,
    pub tpd: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuotaScope {
    /// Each model has its own quota.
    #[default]
    Model,
    /// One quota shared by all models of the provider.
    Provider,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    #[default]
    OpenaiCompat,
}

/// A provider and its models, tried in order: either `models` or a single `model`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlmProvider {
    #[serde(default)]
    pub kind: ProviderKind,
    pub base_url: String,
    pub key_env: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub models: Vec<LlmModel>,
    #[serde(default)]
    pub quota_scope: QuotaScope,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(flatten)]
    pub limits: Limits,
    #[serde(default = "utc")]
    pub day_reset_tz: String,
    #[serde(default)]
    pub trains_on_data: bool,
    #[serde(default = "minute")]
    pub timeout_s: f64,
    #[serde(default = "yes")]
    pub json_mode: bool,
}

fn utc() -> String {
    "UTC".into()
}

fn minute() -> f64 {
    60.0
}

impl LlmProvider {
    /// The models in order, with the provider's limits filled in where a model sets none.
    pub fn resolved_models(&self) -> Vec<LlmModel> {
        let one = self.model.iter().filter(|m| !m.is_empty()).map(|id| LlmModel {
            id: id.clone(),
            enabled: true,
            ..LlmModel::default()
        });
        let p = &self.limits;
        self.models
            .iter()
            .cloned()
            .chain(one)
            .map(|m| LlmModel {
                limits: Limits {
                    rpm: m.limits.rpm.or(p.rpm),
                    rpd: m.limits.rpd.or(p.rpd),
                    tpm: m.limits.tpm.or(p.tpm),
                    tpd: m.limits.tpd.or(p.tpd),
                },
                timeout_s: m.timeout_s.or(Some(self.timeout_s)),
                ..m
            })
            .collect()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlmTask {
    /// `provider` (all its models, in order) or `provider/model-id`.
    pub chain: Vec<String>,
    #[serde(default = "v1")]
    pub prompt_version: String,
    #[serde(default = "cool")]
    pub temperature: f64,
    #[serde(default = "thousand")]
    pub max_tokens: i64,
}

fn v1() -> String {
    "v1".into()
}

fn cool() -> f64 {
    0.2
}

fn thousand() -> i64 {
    1024
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Redaction {
    #[default]
    Required,
    Off,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LlmConfig {
    pub providers: Ordered<LlmProvider>,
    pub tasks: Ordered<LlmTask>,
    pub pii_redaction: Redaction,
    pub personal_on_training_providers: bool,
    pub breaker_threshold: i64,
    pub breaker_minutes: f64,
    pub default_cooldown_s: f64,
    pub retry_backoff_s: f64,
    /// Personal values replaced by placeholders before personal requests (ADR 0008).
    pub pii_values: Ordered<Vec<String>>,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            providers: Ordered::default(),
            tasks: Ordered::default(),
            pii_redaction: Redaction::Required,
            personal_on_training_providers: false,
            breaker_threshold: 3,
            breaker_minutes: 15.0,
            default_cooldown_s: 60.0,
            retry_backoff_s: 2.0,
            pii_values: Ordered::default(),
        }
    }
}

impl LlmConfig {
    /// A typo in a chain fails at the start, not later as a skipped target.
    pub fn check(self) -> Result<Self> {
        let mut problems = Vec::new();
        for (name, p) in &self.providers.0 {
            if p.model.as_ref().is_some_and(|m| !m.is_empty()) != p.models.is_empty() {
                problems.push(format!(
                    "providers.{name}: set exactly one of `model` or `models`"
                ));
            }
        }
        for (task, t) in &self.tasks.0 {
            for entry in &t.chain {
                let (name, model) = entry.split_once('/').unwrap_or((entry, ""));
                match self.providers.get(name) {
                    None => problems.push(format!("tasks.{task}.chain: unknown provider {name:?}")),
                    Some(p) if !model.is_empty() && !p.resolved_models().iter().any(|m| m.id == model) => {
                        problems.push(format!(
                            "tasks.{task}.chain: provider {name:?} has no model {model:?}"
                        ));
                    }
                    Some(_) => {}
                }
            }
        }
        if problems.is_empty() {
            Ok(self)
        } else {
            Err(Error::Config(format!("llm.yaml: {}", problems.join("; "))))
        }
    }
}

/// Never printed: there is no Debug that shows the values.
#[derive(Default)]
pub struct Secrets(HashMap<String, String>);

impl Secrets {
    pub fn new(values: HashMap<String, String>) -> Self {
        Self(values)
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    pub fn values(&self) -> impl Iterator<Item = String> + '_ {
        self.0.values().cloned()
    }
}

pub struct Config {
    /// JOBPIPE_HOME: config/, data/, kb/.
    pub home: PathBuf,
    pub db_path: PathBuf,
    pub prompts_dir: PathBuf,
    pub llm: LlmConfig,
    pub settings: Settings,
    pub policy: Policy,
    pub sources: Sources,
    pub companies: Companies,
    pub filters: Filters,
    pub protected: Protected,
    pub secrets: Secrets,
}

impl Config {
    /// Where the database is; backups and screenshots lie beside it.
    pub fn data_dir(&self) -> &Path {
        self.db_path.parent().unwrap_or(Path::new("."))
    }
}

fn parse<T: DeserializeOwned + Default>(name: &str, text: &str) -> Result<T> {
    let value: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(text).map_err(|e| Error::Config(format!("{name}: {e}")))?;
    if value.is_null() {
        return Ok(T::default()); // an empty file, or comments only
    }
    serde_yaml_ng::from_value(value).map_err(|e| Error::Config(format!("{name}: {e}")))
}

/// One YAML file; the defaults when it is not there.
pub fn read<T: DeserializeOwned + Default>(dir: &Path, name: &str) -> Result<T> {
    let path = dir.join(name);
    if !path.exists() {
        return Ok(T::default());
    }
    parse(
        name,
        &std::fs::read_to_string(&path).map_err(|e| Error::Config(format!("{}: {e}", path.display())))?,
    )
}

pub fn parse_env_file(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines().map(str::trim).filter(|l| !l.starts_with('#')) {
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        let quoted = |q: char| value.len() >= 2 && value.starts_with(q) && value.ends_with(q);
        let value = if quoted('"') || quoted('\'') {
            &value[1..value.len() - 1]
        } else {
            value
        };
        if !value.is_empty() {
            out.insert(key.trim().to_owned(), value.to_owned());
        }
    }
    out
}

/// `$JOBPIPE_HOME`, else `~/.jobpipe`.
pub fn home() -> Result<PathBuf> {
    if let Some(h) = std::env::var_os("JOBPIPE_HOME").filter(|h| !h.is_empty()) {
        return Ok(h.into());
    }
    std::env::home_dir()
        .map(|h| h.join(".jobpipe"))
        .ok_or_else(|| Error::Config("no home directory".into()))
}

fn secrets_file(home: &Path) -> PathBuf {
    let system = Path::new("/etc/jobpipe/secrets.env");
    match std::env::var_os("JOBPIPE_SECRETS").filter(|s| !s.is_empty()) {
        Some(s) => s.into(),
        None if system.exists() => system.into(),
        None => home.join("secrets.env"),
    }
}

pub fn load(home: &Path) -> Result<Config> {
    let dir = home.join("config");
    let settings = read::<Settings>(&dir, "settings.yaml")?.check()?;
    let llm = read::<LlmConfig>(&dir, "llm.yaml")?.check()?;
    let file = secrets_file(home);
    let mut secrets = HashMap::new();
    if file.exists() {
        let text = std::fs::read_to_string(&file).map_err(|e| Error::Config(format!("secrets file: {e}")))?;
        secrets = parse_env_file(&text);
    }
    let names = [
        &settings.telegram.token_env,
        "WORKER_TOKEN",
        "GMAIL_APP_PASSWORD",
        "CALENDAR_ICS_URL",
    ];
    for name in names
        .into_iter()
        .chain(llm.providers.0.iter().map(|(_, p)| p.key_env.as_str()))
    {
        if let Ok(v) = std::env::var(name)
            && !v.is_empty()
        {
            secrets.insert(name.to_owned(), v);
        }
    }
    Ok(Config {
        home: home.to_owned(),
        db_path: home.join("data").join("jobpipe.db"),
        prompts_dir: std::env::var_os("JOBPIPE_PROMPTS")
            .filter(|p| !p.is_empty())
            .map_or_else(|| PathBuf::from("/opt/jobpipe/prompts"), PathBuf::from),
        settings,
        llm,
        policy: read(&dir, "policy.yaml")?,
        sources: read(&dir, "sources.yaml")?,
        companies: read(&dir, "companies.yaml")?,
        filters: read(&dir, "filters.yaml")?,
        protected: read(&dir, "protected.yaml")?,
        secrets: Secrets(secrets),
    })
}

/// The files in `config.example/`, for tests.
#[cfg(any(test, feature = "testing"))]
pub fn example() -> Config {
    macro_rules! example {
        ($name:literal) => {
            parse(
                $name,
                include_str!(concat!("../../../../config.example/", $name)),
            )
            .expect($name)
        };
    }
    Config {
        home: PathBuf::new(),
        db_path: PathBuf::new(),
        prompts_dir: concat!(env!("CARGO_MANIFEST_DIR"), "/../../../prompts").into(),
        settings: example!("settings.yaml"),
        llm: example!("llm.yaml"),
        policy: example!("policy.yaml"),
        sources: example!("sources.yaml"),
        companies: example!("companies.yaml"),
        filters: example!("filters.yaml"),
        protected: example!("protected.yaml"),
        secrets: Secrets::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_config_loads() {
        let c = example();
        assert_eq!(c.sources.sources.0[0].0, "greenhouse", "in the order of the file");
        assert!(c.sources.sources.0[0].1.enabled);
        let amazon = &c.sources.sources.get("amazon").unwrap().params;
        assert_eq!(
            (amazon["query"].as_str(), amazon["max_pages"].as_i64()),
            (Some("c++"), Some(3))
        );
        assert!(
            c.companies
                .companies
                .iter()
                .any(|x| x.token == "imc" && x.enabled)
        );
        assert!(c.filters.title_include.contains(&"c++".to_owned()));
        assert_eq!(c.protected.companies[0].reason, "target_tier1");
    }

    #[test]
    fn a_typo_is_an_error_and_an_empty_file_is_the_default() {
        assert!(parse::<Filters>("filters.yaml", "title_includes: [x]").is_err());
        assert!(parse::<Sources>("sources.yaml", "sources: {hn: {enable: true}}").is_err());
        assert!(parse::<Sources>("sources.yaml", "sources: {hn: {engine: go}}").is_err());
        let company = |ats: &str| format!("companies: [{{name: A, ats: {ats}, token: a}}]");
        assert!(parse::<Companies>("companies.yaml", &company("lever")).is_ok());
        assert!(parse::<Companies>("companies.yaml", &company("greenhose")).is_err());
        assert_eq!(
            parse::<Sources>("sources.yaml", "# nothing\n")
                .unwrap()
                .health_alert_after,
            3
        );
        assert_eq!(
            parse::<Settings>("settings.yaml", "label: {batch_size: 3}")
                .unwrap()
                .log_level,
            "INFO"
        );
    }

    #[test]
    fn limits_that_cannot_work_and_unknown_llm_targets_are_errors() {
        let settings = |yaml: &str| parse::<Settings>("settings.yaml", yaml).and_then(Settings::check);
        assert!(settings("queue: {lease_seconds: 900}").is_ok());
        assert!(settings("queue: {lease_seconds: 300}").is_err());
        assert!(settings("runner: {max_seconds: 300}").is_err());
        assert!(settings("label: {batch: 3}").is_err());
        let llm = |chain: &str| {
            let yaml = format!(
                "providers: {{g: {{base_url: u, key_env: K, rpm: 5, models: [{{id: a, rpm: 1}}, {{id: b}}]}}}}\n\
                 tasks: {{t: {{chain: [{chain}]}}}}"
            );
            parse::<LlmConfig>("llm.yaml", &yaml).and_then(LlmConfig::check)
        };
        let models = llm("g/b").unwrap().providers.0[0].1.resolved_models();
        assert_eq!((models[0].limits.rpm, models[1].limits.rpm), (Some(1), Some(5)));
        assert_eq!(models[1].timeout_s, Some(60.0));
        assert!(llm("g/c").is_err() && llm("h").is_err());
        for typo in ["rpms: 5", "models: [{id: a, rpms: 1}]"] {
            let yaml = format!("providers: {{g: {{base_url: u, key_env: K, model: m, {typo}}}}}");
            assert!(parse::<LlmConfig>("llm.yaml", &yaml).is_err(), "{typo}");
        }
        assert!(example().llm.check().is_ok());
    }

    #[test]
    fn env_file() {
        let e = parse_env_file("# c\nexport A='x y'\nB = z\nC=\nnoise\n");
        assert_eq!((e["A"].as_str(), e["B"].as_str(), e.len()), ("x y", "z", 2));
    }
}
