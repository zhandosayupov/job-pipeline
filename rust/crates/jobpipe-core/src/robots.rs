//! robots.txt rules as Python's `urllib.robotparser` applies them: the first group whose agent is part of our name
//! wins, then `*`; inside a group the first matching line wins.

use crate::pystr::splitlines;

#[derive(Default, Clone)]
struct Group {
    agents: Vec<String>,
    rules: Vec<(String, bool)>,
}

pub struct Robots {
    groups: Vec<Group>,
    default: Option<Group>,
}

impl Robots {
    pub fn disallow_all() -> Self {
        Self::parse("User-agent: *\nDisallow: /")
    }

    pub fn parse(text: &str) -> Self {
        #[derive(PartialEq)]
        enum Saw {
            Nothing,
            Agent,
            Rule,
        }
        let mut out = Self {
            groups: Vec::new(),
            default: None,
        };
        let (mut state, mut group) = (Saw::Nothing, Group::default());
        for raw in splitlines(text) {
            if raw.is_empty() {
                if state == Saw::Rule {
                    out.add(std::mem::take(&mut group));
                }
                group = Group::default();
                state = Saw::Nothing;
            }
            let line = raw.split('#').next().unwrap_or("").trim();
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let value = unquote(value.trim());
            match key.trim().to_lowercase().as_str() {
                "user-agent" => {
                    if state == Saw::Rule {
                        out.add(std::mem::take(&mut group));
                    }
                    group.agents.push(value);
                    state = Saw::Agent;
                }
                allow @ ("allow" | "disallow") if state != Saw::Nothing => {
                    // an empty Disallow allows everything
                    group
                        .rules
                        .push((quote(&value), allow == "allow" || value.is_empty()));
                    state = Saw::Rule;
                }
                "crawl-delay" | "request-rate" if state != Saw::Nothing => state = Saw::Rule,
                _ => {}
            }
        }
        if state == Saw::Rule {
            out.add(group);
        }
        out
    }

    fn add(&mut self, group: Group) {
        if !group.agents.iter().any(|a| a == "*") {
            self.groups.push(group);
        } else if self.default.is_none() {
            self.default = Some(group);
        }
    }

    /// `path` is the part of the URL after the host, query included.
    pub fn allows(&self, user_agent: &str, path: &str) -> bool {
        let agent = user_agent.split('/').next().unwrap_or("").to_lowercase();
        let path = quote(&unquote(if path.is_empty() { "/" } else { path }));
        self.groups
            .iter()
            .find(|g| g.agents.iter().any(|a| agent.contains(&a.to_lowercase())))
            .or(self.default.as_ref())
            .and_then(|g| {
                g.rules
                    .iter()
                    .find(|(p, _)| p == "*" || path.starts_with(p.as_str()))
            })
            .is_none_or(|(_, allowed)| *allowed)
    }
}

fn unquote(s: &str) -> String {
    let hex = |b: Option<&u8>| b.and_then(|b| (*b as char).to_digit(16));
    let (bytes, mut out, mut i) = (s.as_bytes(), Vec::with_capacity(s.len()), 0);
    while i < bytes.len() {
        match (bytes[i], hex(bytes.get(i + 1)), hex(bytes.get(i + 2))) {
            (b'%', Some(a), Some(b)) => {
                out.push((a * 16 + b) as u8);
                i += 3;
            }
            (b, ..) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"_.-~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_and_order() {
        let r = Robots::parse("User-agent: jobpipe\nAllow: /a/b\nDisallow: /a\n\nUser-agent: *\nDisallow: /");
        assert!(r.allows("jobpipe/0.1 (+x)", "/a/b/c") && r.allows("jobpipe/0.1", "/z?x=1"));
        assert!(!r.allows("jobpipe/0.1", "/a/c") && !r.allows("other/1", "/z"));
        assert!(Robots::parse("User-agent: *\nDisallow:\n").allows("x", "/a"));
        assert!(Robots::parse("").allows("x", "/a"));
        assert!(!Robots::disallow_all().allows("x", ""));
        assert!(!Robots::parse("User-agent: *\nDisallow: /*?q=\nDisallow: /%7Ejoe").allows("x", "/~joe/1"));
    }
}
