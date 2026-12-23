//! Versioned prompt files and the redaction of personal values (`services/prompts.py`, `services/pii.py`, ADR 0008).

use std::path::Path;
use std::sync::LazyLock;

use jobpipe_core::pystr::{PyRegex, escape, strip};
use jobpipe_core::{Error, Result};
use serde_json::{Value, json};

static VAR: LazyLock<PyRegex> =
    LazyLock::new(|| PyRegex::new(r"\{\{\s*([a-z_][a-z0-9_]*)\s*\}\}", false).expect("a valid pattern"));

/// `prompts/<task>/<version>.md` with its variables filled in, as chat messages.
pub fn render(root: &Path, task: &str, version: &str, variables: &[(&str, &str)]) -> Result<Vec<Value>> {
    let path = root.join(task).join(format!("{version}.md"));
    let text = std::fs::read_to_string(&path)
        .map_err(|e| Error::Config(format!("prompt {}: {e}", path.display())))?
        .replace("\r\n", "\n");
    let (mut system, mut user, mut current) = (None, None, None);
    for line in text.split_inclusive('\n') {
        match section(line) {
            Some(s) => {
                let of = if s == "system" { &mut system } else { &mut user };
                *of = Some(String::new());
                current = Some(s);
            }
            None => match current {
                Some("system") => system.get_or_insert_default().push_str(line),
                Some(_) => user.get_or_insert_default().push_str(line),
                None => {}
            },
        }
    }
    let user = user.ok_or_else(|| Error::Config(format!("{}: needs a '## user' section", path.display())))?;
    let mut messages = Vec::new();
    if let Some(s) = system.as_deref().map(strip).filter(|s| !s.is_empty()) {
        messages.push(json!({"role": "system", "content": fill(s, variables)?}));
    }
    messages.push(json!({"role": "user", "content": fill(strip(&user), variables)?}));
    Ok(messages)
}

fn section(line: &str) -> Option<&'static str> {
    let rest = line.strip_prefix("##")?;
    let word = strip(rest);
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    ["system", "user"]
        .into_iter()
        .find(|s| word.eq_ignore_ascii_case(s))
}

/// A missing variable is an error: a prompt never goes out with a hole in it.
fn fill(template: &str, variables: &[(&str, &str)]) -> Result<String> {
    let (mut out, mut from, mut missing) = (String::with_capacity(template.len()), 0, Vec::new());
    for groups in VAR.captures_iter(template) {
        let (Some((a, b)), Some((c, d))) = (groups[0], groups[1]) else {
            continue;
        };
        let name = &template[c..d];
        out.push_str(&template[from..a]);
        from = b;
        match variables.iter().find(|(n, _)| *n == name) {
            Some((_, value)) => out.push_str(value),
            None => missing.push(name),
        }
    }
    if !missing.is_empty() {
        missing.sort_unstable();
        missing.dedup();
        return Err(Error::Invalid(format!("missing prompt variables: {missing:?}")));
    }
    out.push_str(&template[from..]);
    Ok(out)
}

/// Replaces personal values by `{{LABEL}}` before a request, and puts the first value of each label back after it.
pub struct Pseudonymizer {
    patterns: Vec<(PyRegex, String)>,
    restore: Vec<(String, String)>,
}

impl Pseudonymizer {
    pub fn new(values: &[(String, Vec<String>)]) -> Result<Self> {
        let (mut pairs, mut restore) = (Vec::new(), Vec::new());
        for (label, variants) in values {
            let clean: Vec<&String> = variants.iter().filter(|v| !strip(v).is_empty()).collect();
            let Some(first) = clean.first() else { continue };
            let placeholder = format!("{{{{{}}}}}", label.to_uppercase());
            restore.push((placeholder.clone(), (*first).clone()));
            pairs.extend(clean.into_iter().map(|v| (v, placeholder.clone())));
        }
        pairs.sort_by_key(|(v, _)| std::cmp::Reverse(v.chars().count())); // a full name before its parts
        let patterns = pairs
            .into_iter()
            .map(|(v, p)| Ok((PyRegex::new(&escape(v), true).map_err(Error::Config)?, p)))
            .collect::<Result<_>>()?;
        Ok(Self { patterns, restore })
    }

    pub fn redact(&self, text: &str) -> String {
        let hide =
            |text: String, (pattern, placeholder): &(PyRegex, String)| pattern.replace(&text, placeholder);
        self.patterns.iter().fold(text.to_owned(), hide)
    }

    pub fn restore(&self, text: &str) -> String {
        let show = |text: String, (placeholder, value): &(String, String)| text.replace(placeholder, value);
        self.restore.iter().fold(text.to_owned(), show)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values() -> Vec<(String, Vec<String>)> {
        let v = |x: &[&str]| x.iter().map(|s| (*s).to_owned()).collect();
        vec![
            ("name".into(), v(&["Jane Roe", "Jane"])),
            ("EMAIL".into(), v(&["", "j.roe@example.com"])),
            ("PHONE".into(), v(&[" "])),
        ]
    }

    #[test]
    fn personal_values_leave_as_placeholders_and_come_back() {
        let p = Pseudonymizer::new(&values()).unwrap();
        let hidden = p.redact("JANE ROE (jane) j.roe@example.com jxroe@example.com");
        assert_eq!(hidden, "{{NAME}} ({{NAME}}) {{EMAIL}} jxroe@example.com");
        assert_eq!(
            p.restore("Hi {{NAME}}, {{EMAIL}}"),
            "Hi Jane Roe, j.roe@example.com"
        );
    }

    #[test]
    fn a_prompt_is_filled_once_and_never_with_a_hole() {
        let vars = [("a", "{{b}}"), ("b", "x")];
        assert_eq!(fill("{{a}} {{ b }} {{B}}", &vars).unwrap(), "{{b}} x {{B}}");
        let e = fill("{{c}} {{a}} {{c}}", &vars).unwrap_err().to_string();
        assert!(e.contains("[\"c\"]"), "{e}");
    }

    #[test]
    fn the_prompts_of_the_repository_load() {
        let root = jobpipe_core::config::example().prompts_dir;
        let m = render(&root, "ping", "v1", &[("word", "pong")]).unwrap();
        assert_eq!(m.len(), 2);
        assert!(
            m[1]["content"]
                .as_str()
                .unwrap()
                .ends_with("{\"ok\": true, \"echo\": \"pong\"}")
        );
        assert!(render(&root, "ping", "v9", &[]).is_err());
    }
}
