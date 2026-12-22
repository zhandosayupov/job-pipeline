//! Protected pool (`services/protected.py`): companies that never get automatic actions.

use std::collections::HashMap;

use jiff::civil::Date;
use jobpipe_core::config::{Protected, ProtectedEntry};
use jobpipe_core::{Error, Result};

use crate::posting::Posting;
use crate::text::norm_company;

pub struct Pool {
    entries: Vec<ProtectedEntry>,
    names: HashMap<String, usize>,
    tokens: HashMap<String, usize>,
}

fn host_of(url: &str) -> String {
    let rest = url.split_once("//").map_or("", |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or("");
    host.split(':').next().unwrap_or("").to_lowercase()
}

impl Pool {
    pub fn new(cfg: &Protected, today: Date) -> Result<Self> {
        let mut entries = Vec::new();
        for e in &cfg.companies {
            // An unreadable date stops the run: guessing "expired" would open a protected company.
            let until = e
                .until
                .as_deref()
                .filter(|u| !u.is_empty())
                .map(str::parse::<Date>)
                .transpose();
            let until =
                until.map_err(|_| Error::Config(format!("protected.yaml: {}: bad `until`", e.name)))?;
            if until.is_none_or(|d| d >= today) {
                entries.push(e.clone());
            }
        }
        let (mut names, mut tokens) = (HashMap::new(), HashMap::new());
        for (i, e) in entries.iter().enumerate() {
            for name in std::iter::once(&e.name).chain(&e.aliases) {
                names.insert(norm_company(name), i);
            }
            for token in &e.ats_tokens {
                tokens.insert(token.to_lowercase(), i);
            }
        }
        names.remove("");
        Ok(Self {
            entries,
            names,
            tokens,
        })
    }

    pub fn find(&self, p: &Posting) -> Option<&ProtectedEntry> {
        if let Some(i) = self.names.get(&norm_company(&p.company)) {
            return Some(&self.entries[*i]);
        }
        if matches!(p.source.as_str(), "greenhouse" | "ashby" | "lever")
            && let Some((token, _)) = p.source_job_id.split_once(':')
            && let Some(i) = self.tokens.get(&token.to_lowercase())
        {
            return Some(&self.entries[*i]);
        }
        let host = host_of(&p.url);
        self.entries.iter().filter(|_| !host.is_empty()).find(|e| {
            e.domains.iter().any(|d| {
                let d = d.to_lowercase();
                let d = d.trim_start_matches('.');
                host == d || host.strip_suffix(d).is_some_and(|sub| sub.ends_with('.'))
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use jobpipe_core::config::example;

    use super::*;

    #[test]
    fn matches_by_name_token_and_host() {
        let pool = Pool::new(&example().protected, "2026-12-23".parse().unwrap()).unwrap();
        let find = |company: &str, url: &str, source: &str, id: &str| {
            let p = Posting {
                company: company.into(),
                url: url.into(),
                source: source.into(),
                source_job_id: id.into(),
                ..Posting::default()
            };
            pool.find(&p).map(|e| e.name.clone())
        };
        assert_eq!(find("IMC Trading B.V.", "", "hn", "1").as_deref(), Some("IMC"));
        assert_eq!(
            find("X", "", "greenhouse", "OptiverPrivate:1").as_deref(),
            Some("Optiver")
        );
        assert_eq!(
            find("X", "https://careers.drw.com:443/a", "hn", "1").as_deref(),
            Some("DRW")
        );
        assert_eq!(find("X", "https://notdrw.com/a", "hn", "1"), None);
        assert_eq!(find("", "", "hn", "1"), None);
    }

    #[test]
    fn an_entry_ends_with_its_date() {
        let mut cfg = example().protected;
        cfg.companies.truncate(1);
        cfg.companies[0].until = Some("2026-12-22".into());
        let count = |cfg: &Protected| Pool::new(cfg, "2026-12-23".parse().unwrap()).map(|p| p.entries.len());
        assert_eq!(count(&cfg).unwrap(), 0);
        cfg.companies[0].until = Some("soon".into());
        assert!(count(&cfg).is_err());
    }
}
