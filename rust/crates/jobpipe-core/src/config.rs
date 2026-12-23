//! Configuration (`config/settings.py`): the YAML files in `$JOBPIPE_HOME/config` plus secrets.env. Only the parts the
//! ported commands use.
//!
//! Files ported in full refuse unknown keys, as Python does. `settings.yaml` and `policy.yaml` are read in part:
//! Python validates the rest of them.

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
#[serde(default)]
pub struct Settings {
    pub timezone: String,
    pub telegram: TelegramCfg,
    pub log_level: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            timezone: "Asia/Almaty".into(),
            telegram: TelegramCfg::default(),
            log_level: "INFO".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Policy {
    pub work_authorized_countries: Vec<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            work_authorized_countries: ["KZ", "AM", "KG", "BY", "RU"].map(String::from).to_vec(),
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

/// The sources in the order of the file: with two copies of a job, the source that comes first keeps it.
#[derive(Debug, Clone, Default)]
pub struct SourceList(pub Vec<(String, SourceCfg)>);

impl SourceList {
    pub fn get(&self, name: &str) -> Option<&SourceCfg> {
        self.0.iter().find(|(n, _)| n == name).map(|(_, cfg)| cfg)
    }
}

impl<'de> Deserialize<'de> for SourceList {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        use serde::de::Error as _;
        let map = serde_yaml_ng::Mapping::deserialize(d)?;
        let row = |(name, cfg)| {
            let name = String::deserialize(name).map_err(D::Error::custom)?;
            let cfg = SourceCfg::deserialize(cfg).map_err(|e| D::Error::custom(format!("{name}: {e}")))?;
            Ok((name, cfg))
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

/// Never printed: there is no Debug that shows the values.
#[derive(Default)]
pub struct Secrets(HashMap<String, String>);

impl Secrets {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    pub fn values(&self) -> impl Iterator<Item = String> + '_ {
        self.0.values().cloned()
    }
}

pub struct Config {
    pub db_path: PathBuf,
    pub settings: Settings,
    pub policy: Policy,
    pub sources: Sources,
    pub companies: Companies,
    pub filters: Filters,
    pub protected: Protected,
    pub secrets: Secrets,
}

fn parse<T: DeserializeOwned + Default>(name: &str, text: &str) -> Result<T> {
    let value: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(text).map_err(|e| Error::Config(format!("{name}: {e}")))?;
    if value.is_null() {
        return Ok(T::default()); // an empty file, or comments only
    }
    serde_yaml_ng::from_value(value).map_err(|e| Error::Config(format!("{name}: {e}")))
}

fn read<T: DeserializeOwned + Default>(dir: &Path, name: &str) -> Result<T> {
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
    let settings: Settings = read(&dir, "settings.yaml")?;
    let file = secrets_file(home);
    let mut secrets = HashMap::new();
    if file.exists() {
        let text = std::fs::read_to_string(&file).map_err(|e| Error::Config(format!("secrets file: {e}")))?;
        secrets = parse_env_file(&text);
    }
    if let Ok(v) = std::env::var(&settings.telegram.token_env)
        && !v.is_empty()
    {
        secrets.insert(settings.telegram.token_env.clone(), v);
    }
    Ok(Config {
        db_path: home.join("data").join("jobpipe.db"),
        settings,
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
        db_path: PathBuf::new(),
        settings: example!("settings.yaml"),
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
    fn env_file() {
        let e = parse_env_file("# c\nexport A='x y'\nB = z\nC=\nnoise\n");
        assert_eq!((e["A"].as_str(), e["B"].as_str(), e.len()), ("x y", "z", 2));
    }
}
