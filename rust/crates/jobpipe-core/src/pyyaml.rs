//! Strings as PyYAML's `safe_dump(..., allow_unicode=True, width=1000)` writes them inside a block list of mappings, so
//! a file both versions append to looks the same whichever wrote it.

use std::sync::LazyLock;

use serde_yaml_ng::Value;

use crate::pystr::PyRegex;

const WIDTH: usize = 1000;
/// Where a wrapped or broken string goes on: the indent of the mapping's keys (2) and one step more.
const INDENT: usize = 4;

/// Plain text PyYAML reads as something else than a string (its `resolver.py`).
static NOT_A_STRING: LazyLock<PyRegex> = LazyLock::new(|| {
    let rx = concat!(
        r"^(?:yes|Yes|YES|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF",
        r"|[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+][0-9]+)?|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?",
        r"|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN)",
        r"|[-+]?0b[0-1_]+|[-+]?0[0-7_]+|[-+]?(?:0|[1-9][0-9_]*)|[-+]?0x[0-9a-fA-F_]+",
        r"|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+|<<|=|~|null|Null|NULL|",
        r"|[0-9]{4}-[0-9][0-9]-[0-9][0-9]",
        r"|[0-9]{4}-[0-9][0-9]?-[0-9][0-9]?(?:[Tt]|[ \t]+)[0-9][0-9]?:[0-9][0-9]:[0-9][0-9](?:\.[0-9]*)?",
        r"(?:[ \t]*(?:Z|[-+][0-9][0-9]?(?::[0-9][0-9])?))?)$",
    );
    PyRegex::new(rx, false).expect("a valid built-in pattern")
});

fn is_break(c: char) -> bool {
    matches!(c, '\n' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

#[derive(PartialEq)]
enum Style {
    Plain,
    Single,
    Double,
}

/// `Emitter.analyze_scalar` and `choose_scalar_style` for a value in a block mapping or list.
fn style(s: &[char], text: &str) -> Style {
    let (Some(first), Some(last)) = (s.first(), s.last()) else {
        return Style::Single;
    };
    let blank = |c: Option<&char>| c.is_none_or(|c| matches!(c, '\0' | ' ' | '\t' | '\r') || is_break(*c));
    let special = |c: char| {
        !(c == '\n'
            || matches!(c, ' '..='~' | '\u{85}' | '\u{a0}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}')
            || ('\u{10000}'..'\u{10ffff}').contains(&c))
            || c == '\u{feff}'
    };
    let pair = |a: fn(char) -> bool, b: fn(char) -> bool| s.windows(2).any(|w| a(w[0]) && b(w[1]));
    if s.iter().any(|c| special(*c)) || pair(is_break, |c| c == ' ') || pair(|c| c == ' ', is_break) {
        return Style::Double;
    }
    let indicator = matches!(
        first,
        '#' | ',' | '[' | ']' | '{' | '}' | '&' | '*' | '!' | '|' | '>' | '\'' | '"' | '%' | '@' | '`'
    ) || matches!(first, '?' | ':' | '-') && blank(s.get(1))
        || text.starts_with("---")
        || text.starts_with("...")
        || (1..s.len()).any(|i| s[i] == ':' && blank(s.get(i + 1)) || s[i] == '#' && blank(s.get(i - 1)));
    let edge = *first == ' ' || *last == ' ';
    // Text that serde_yaml reads as a number and PyYAML does not ("1e3", "0o17") gets quotes PyYAML would leave out:
    // both read it back as text then.
    let ours = || matches!(serde_yaml_ng::from_str(text), Ok(Value::String(read)) if read == text);
    if indicator || edge || s.iter().any(|c| is_break(*c)) || NOT_A_STRING.is_match(text) || !ours() {
        return Style::Single;
    }
    Style::Plain
}

/// The value of a key, or an item of a list, after `column` characters of its line (`  answer:`, `  -`). It starts with
/// the space that separates it from them.
pub fn scalar(text: &str, column: usize) -> String {
    let s: Vec<char> = text.chars().collect();
    let style = style(&s, text);
    let mut w = Writer {
        out: " ".to_owned(),
        column: column + 1,
    };
    match style {
        Style::Plain => w.folded(&s, false),
        Style::Single => {
            w.put(&['\'']);
            w.folded(&s, true);
            w.put(&['\'']);
        }
        Style::Double => w.escaped(&s),
    }
    w.out
}

struct Writer {
    out: String,
    column: usize,
}

impl Writer {
    fn put(&mut self, s: &[char]) {
        self.out.extend(s);
        self.column += s.len();
    }

    fn indent(&mut self) {
        self.out.push_str(&" ".repeat(INDENT));
        self.column = INDENT;
    }

    fn wrap(&mut self) {
        self.out.push('\n');
        self.indent();
    }

    /// `write_plain` and `write_single_quoted`: a line past the width is broken at a single space.
    fn folded(&mut self, s: &[char], quoted: bool) {
        let kind = |c: char| (c == ' ', is_break(c));
        let mut start = 0;
        for run in s.chunk_by(|a, b| kind(*a) == kind(*b)) {
            let end = start + run.len();
            match kind(run[0]) {
                (true, _) if run.len() == 1 && self.column > WIDTH && start != 0 && end != s.len() => {
                    self.wrap()
                }
                (_, true) => {
                    if run[0] == '\n' {
                        self.out.push('\n');
                    }
                    self.out.extend(run);
                    self.indent();
                }
                _ => {
                    for c in run {
                        self.put(if quoted && *c == '\'' {
                            &['\'', '\'']
                        } else {
                            std::slice::from_ref(c)
                        });
                    }
                }
            }
            start = end;
        }
    }

    /// `write_double_quoted`.
    fn escaped(&mut self, s: &[char]) {
        self.put(&['"']);
        let mut start = 0; // of the text not written yet; past `end` after an escape
        for end in 0..=s.len() {
            let c = s.get(end).copied();
            let escape = c.and_then(escape);
            if (c.is_none() || escape.is_some()) && start < end {
                self.put(&s[start..end]);
                start = end;
            }
            if let Some(e) = escape {
                self.put(&e.chars().collect::<Vec<_>>());
                start = end + 1;
            }
            let waiting = end.saturating_sub(start);
            let inside = 0 < end && end + 1 < s.len();
            if inside && (c == Some(' ') || start >= end) && self.column + waiting > WIDTH {
                if waiting > 0 {
                    self.put(&s[start..end]);
                    start = end;
                }
                self.put(&['\\']);
                self.wrap();
                if s[start] == ' ' {
                    self.put(&['\\']);
                }
            }
        }
        self.put(&['"']);
    }
}

fn escape(c: char) -> Option<String> {
    let short = match c {
        '\0' => '0',
        '\x07' => 'a',
        '\x08' => 'b',
        '\t' => 't',
        '\n' => 'n',
        '\x0b' => 'v',
        '\x0c' => 'f',
        '\r' => 'r',
        '\x1b' => 'e',
        '"' | '\\' => c,
        '\u{85}' => 'N',
        '\u{2028}' => 'L',
        '\u{2029}' => 'P',
        '\u{feff}' => return Some("\\uFEFF".into()),
        ' '..='~' | '\u{a0}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' => return None,
        ..='\u{ff}' => return Some(format!("\\x{:02X}", u32::from(c))),
        ..='\u{ffff}' => return Some(format!("\\u{:04X}", u32::from(c))),
        _ => return Some(format!("\\U{:08X}", u32::from(c))),
    };
    Some(format!("\\{short}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_only_what_would_read_as_something_else() {
        let same = |s: &str| assert_eq!(scalar(s, 9), format!(" {s}"));
        ["Two weeks.", "a:b", "it's", "Да, готов", "-x", "12 weeks", "a#b"]
            .into_iter()
            .for_each(same);
        let quoted = |s: &str| assert_eq!(scalar(s, 9), format!(" '{s}'"));
        [
            "",
            "Yes",
            "no",
            "12",
            "1.5",
            "2026-12-01",
            "~",
            "a: b",
            "a #b",
            "- x",
            "@x",
            "0x1F",
            "12:30",
        ]
        .into_iter()
        .for_each(quoted);
        ["1e3", "0o17", "-.5"].into_iter().for_each(quoted); // PyYAML leaves these plain
        assert_eq!(scalar("'a' b", 9), " '''a'' b'");
        assert_eq!(scalar("a\nb", 9), " 'a\n\n    b'");
        assert_eq!(scalar("a\n b\t\"", 9), r#" "a\n b\t\"""#);
    }
}
