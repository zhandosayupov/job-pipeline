//! Python string and regular-expression semantics. Rust's own differ in details that would give a job another
//! fingerprint or signal than Python gives it: what `\w`, `\s`, `\b` and `$` match, and what `str.split` splits on.

use std::borrow::Cow;
use std::sync::OnceLock;

use fancy_regex::{Regex, RegexBuilder};
use unicode_properties::{GeneralCategory, GeneralCategoryGroup, UnicodeGeneralCategory};

/// `str.isspace()`: Unicode white space plus the four ASCII separators.
pub fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `\w` of Python's `re`: a letter, a number or `_`. Not a combining mark, which Rust's `\w` includes.
pub fn is_word(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_alphanumeric() || c == '_';
    }
    matches!(
        c.general_category_group(),
        GeneralCategoryGroup::Letter | GeneralCategoryGroup::Number
    )
}

/// The value of a decimal digit in any script. Unicode keeps each script's ten digits together, zero first.
fn decimal(c: char) -> Option<u32> {
    let is_decimal = |c: char| c.general_category() == GeneralCategory::DecimalNumber;
    if c.is_ascii() || !is_decimal(c) {
        return c.to_digit(10);
    }
    let before = (0..u32::from(c)).rev().map_while(char::from_u32);
    Some(before.take_while(|c| is_decimal(*c)).count() as u32 % 10)
}

/// The text with the digits of other scripts as 0-9, which is how `int()` and `float()` read them.
pub fn ascii_digits(s: &str) -> Cow<'_, str> {
    if s.is_ascii() {
        return s.into();
    }
    let ascii = |c| decimal(c).and_then(|d| char::from_digit(d, 10)).unwrap_or(c);
    s.chars().map(ascii).collect::<String>().into()
}

/// `int(s)`, or None where Python raises. A number beyond i64 stops at its ends.
pub fn int(s: &str) -> Option<i64> {
    let s = ascii_digits(strip(s));
    let digits = s.strip_prefix(['-', '+']).unwrap_or(&s);
    let group = |g: &str| !g.is_empty() && g.bytes().all(|b| b.is_ascii_digit());
    if !digits.split('_').all(group) {
        return None;
    }
    let n = digits.replace('_', "").parse().unwrap_or(i64::MAX);
    Some(if s.starts_with('-') { -n } else { n })
}

/// Digits that are not decimal ones (superscripts, circled numbers): `isdigit()` counts them, `int()` refuses them.
const OTHER_DIGITS: [(char, char); 20] = [
    ('\u{b2}', '\u{b3}'),
    ('\u{b9}', '\u{b9}'),
    ('\u{1369}', '\u{1371}'),
    ('\u{19da}', '\u{19da}'),
    ('\u{2070}', '\u{2070}'),
    ('\u{2074}', '\u{2079}'),
    ('\u{2080}', '\u{2089}'),
    ('\u{2460}', '\u{2468}'),
    ('\u{2474}', '\u{247c}'),
    ('\u{2488}', '\u{2490}'),
    ('\u{24ea}', '\u{24ea}'),
    ('\u{24f5}', '\u{24fd}'),
    ('\u{24ff}', '\u{24ff}'),
    ('\u{2776}', '\u{277e}'),
    ('\u{2780}', '\u{2788}'),
    ('\u{278a}', '\u{2792}'),
    ('\u{10a40}', '\u{10a43}'),
    ('\u{10e60}', '\u{10e68}'),
    ('\u{11052}', '\u{1105a}'),
    ('\u{1f100}', '\u{1f10a}'),
];

/// `str.isdigit()`.
pub fn is_digits(s: &str) -> bool {
    let digit = |c| decimal(c).is_some() || OTHER_DIGITS.iter().any(|(a, b)| (*a..=*b).contains(&c));
    !s.is_empty() && s.chars().all(digit)
}

/// `str.split()`.
pub fn split(s: &str) -> impl Iterator<Item = &str> {
    s.split(is_space).filter(|w| !w.is_empty())
}

/// `" ".join(s.split())`.
pub fn squeeze(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for w in split(s) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
    }
    out
}

/// `str.strip()`.
pub fn strip(s: &str) -> &str {
    s.trim_matches(is_space)
}

/// `str.splitlines()`.
pub fn splitlines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut start, mut chars) = (0, s.char_indices().peekable());
    while let Some((i, c)) = chars.next() {
        if !matches!(
            c,
            '\n' | '\r' | '\x0b' | '\x0c' | '\x1c'..='\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}'
        ) {
            continue;
        }
        out.push(&s[start..i]);
        start = i + c.len_utf8();
        if c == '\r' && chars.next_if(|(_, n)| *n == '\n').is_some() {
            start += 1;
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// `s[:n]` in characters.
pub fn head(s: &str, n: usize) -> &str {
    s.char_indices().nth(n).map_or(s, |(i, _)| &s[..i])
}

/// The byte index `n` characters before byte `at` (0 when there are fewer).
pub fn back(s: &str, at: usize, n: usize) -> usize {
    if n == 0 {
        return at;
    }
    s[..at].char_indices().rev().nth(n - 1).map_or(0, |(i, _)| i)
}

/// The byte index `n` characters after byte `at` (the end when there are fewer).
pub fn forward(s: &str, at: usize, n: usize) -> usize {
    s[at..].char_indices().nth(n).map_or(s.len(), |(i, _)| at + i)
}

/// `repr(s)`, for texts that hold a formatted Python list.
pub fn repr(s: &str) -> String {
    use unicode_properties::GeneralCategoryGroup::{Other, Separator};
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in s.chars() {
        match (c, u32::from(c)) {
            ('\n', _) => out.push_str("\\n"),
            ('\r', _) => out.push_str("\\r"),
            ('\t', _) => out.push_str("\\t"),
            _ if c == quote || c == '\\' => out.extend(['\\', c]),
            (' '..='~', _) => out.push(c),
            _ if !c.is_ascii() && !matches!(c.general_category_group(), Other | Separator) => out.push(c),
            (_, n @ ..0x100) => out.push_str(&format!("\\x{n:02x}")),
            (_, n @ ..0x10000) => out.push_str(&format!("\\u{n:04x}")),
            (_, n) => out.push_str(&format!("\\U{n:08x}")),
        }
    }
    out.push(quote);
    out
}

/// `repr` of a list of strings.
pub fn repr_list<S: AsRef<str>>(items: &[S]) -> String {
    let items: Vec<String> = items.iter().map(|s| repr(s.as_ref())).collect();
    format!("[{}]", items.join(", "))
}

const WORD: &str = r"[\p{L}\p{N}_]";

/// A Python pattern on Rust's engine. The usual text takes the fast form, where `\b` is the engine's own. Text with
/// a character the two languages class differently (combining marks, connector punctuation, the Turkish i's) takes
/// the exact form, where `\b` is spelled with lookarounds over Python's `\w`.
pub struct PyRegex {
    pattern: String,
    ignore_case: bool,
    fast: Regex,
    exact: OnceLock<Regex>,
}

impl PyRegex {
    pub fn new(pattern: &str, ignore_case: bool) -> Result<Self, String> {
        let fast = compile(pattern, ignore_case, false)?;
        Ok(Self {
            pattern: pattern.to_owned(),
            ignore_case,
            fast,
            exact: OnceLock::new(),
        })
    }

    fn pick(&self, text: &str) -> &Regex {
        if !needs_exact(text) {
            return &self.fast;
        }
        self.exact.get_or_init(|| {
            compile(&self.pattern, self.ignore_case, true).expect("the fast form of this pattern compiled")
        })
    }

    pub fn is_match(&self, text: &str) -> bool {
        self.pick(text)
            .is_match(text)
            .unwrap_or_else(|e| self.gave_up(&e))
    }

    /// Byte ranges of the matches, left to right.
    pub fn find_iter<'a>(&'a self, text: &'a str) -> impl Iterator<Item = (usize, usize)> + 'a {
        self.pick(text).find_iter(text).map_while(|m| match m {
            Ok(m) => Some((m.start(), m.end())),
            Err(e) => {
                self.gave_up(&e);
                None
            }
        })
    }

    pub fn find(&self, text: &str) -> Option<(usize, usize)> {
        self.find_iter(text).next()
    }

    /// Group 1 of every match.
    pub fn first_groups<'a>(&'a self, text: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.pick(text).captures_iter(text).map_while(|c| match c {
            Ok(c) => Some(c.get(1).map_or("", |g| g.as_str())),
            Err(e) => {
                self.gave_up(&e);
                None
            }
        })
    }

    /// Groups 0, 1, ... of every match, as byte ranges.
    pub fn captures_iter<'a>(
        &'a self,
        text: &'a str,
    ) -> impl Iterator<Item = Vec<Option<(usize, usize)>>> + 'a {
        self.pick(text).captures_iter(text).map_while(|c| match c {
            Ok(c) => Some(c.iter().map(|g| g.map(|g| (g.start(), g.end()))).collect()),
            Err(e) => {
                self.gave_up(&e);
                None
            }
        })
    }

    /// The first match as text: the whole of it, then its groups.
    pub fn groups<'a>(&self, text: &'a str) -> Option<Vec<Option<&'a str>>> {
        let found = self.captures_iter(text).next()?;
        Some(found.into_iter().map(|g| g.map(|(a, b)| &text[a..b])).collect())
    }

    /// `re.split` for a pattern without groups.
    pub fn split<'a>(&self, text: &'a str) -> Vec<&'a str> {
        let (mut out, mut from) = (Vec::new(), 0);
        for (a, b) in self.find_iter(text) {
            out.push(&text[from..a]);
            from = b;
        }
        out.push(&text[from..]);
        out
    }

    /// `re.sub` with a fixed replacement.
    pub fn replace(&self, text: &str, with: &str) -> String {
        self.split(text).join(with)
    }

    /// Python has no step limit, this engine does. Running into it is logged, never silent.
    fn gave_up(&self, e: &fancy_regex::Error) -> bool {
        crate::log::error(
            "pystr",
            "regex gave up",
            serde_json::json!({"pattern": self.pattern, "error": e.to_string()}),
        );
        false
    }
}

fn needs_exact(text: &str) -> bool {
    !text.is_ascii()
        && text.chars().any(|c| {
            !c.is_ascii()
                && (matches!(c, 'İ' | 'ı' | '\u{200c}' | '\u{200d}')
                    || matches!(c.general_category_group(), GeneralCategoryGroup::Mark)
                    || (!is_word(c)
                        && (c.is_alphabetic()
                            || c.general_category_group() == GeneralCategoryGroup::Punctuation
                                && is_connector(c))))
        })
}

fn is_connector(c: char) -> bool {
    c.general_category() == GeneralCategory::ConnectorPunctuation
}

fn compile(pattern: &str, ignore_case: bool, exact: bool) -> Result<Regex, String> {
    let translated = translate(pattern, ignore_case, exact);
    RegexBuilder::new(&translated)
        .case_insensitive(ignore_case)
        .backtrack_limit(20_000_000)
        .build()
        .map_err(|e| format!("{pattern}: {e}"))
}

/// Rewrites the escapes that mean something else in Rust. Not covered, and not used by jobpipe: `[a-z]` ranges
/// matching the Turkish i's one by one, inline `(?i)` flags changing the exact form.
fn translate(p: &str, ignore_case: bool, exact: bool) -> String {
    let mut out = String::with_capacity(p.len() * 2);
    let mut chars = p.chars().peekable();
    let mut class_start: Option<usize> = None; // where the current [...] began in `out`
    while let Some(c) = chars.next() {
        let in_class = class_start.is_some();
        match c {
            '\\' => match chars.next() {
                Some('w') if in_class => out.push_str(r"\p{L}\p{N}_"),
                Some('w') => out.push_str(WORD),
                Some('W') => out.push_str(r"[^\p{L}\p{N}_]"),
                Some('s') if in_class => out.push_str(r"\s\x1c-\x1f"),
                Some('s') => out.push_str(r"[\s\x1c-\x1f]"),
                Some('S') => out.push_str(r"[^\s\x1c-\x1f]"),
                Some('b') if exact && !in_class => {
                    out.push_str(&format!("(?:(?<={WORD})(?!{WORD})|(?<!{WORD})(?={WORD}))"));
                }
                Some('Z') => out.push_str(r"\z"),
                Some(e) => {
                    out.push('\\');
                    out.push(e);
                }
                None => out.push('\\'),
            },
            '[' if !in_class => {
                out.push('[');
                class_start = Some(out.len());
                if chars.next_if_eq(&'^').is_some() {
                    out.push('^');
                }
                if chars.next_if_eq(&']').is_some() {
                    out.push_str(r"\]");
                }
            }
            ']' if in_class => {
                let body = &out[class_start.unwrap_or(0)..];
                if exact && ignore_case && (body.contains("a-z") || body.contains("A-Z")) {
                    out.push_str("İı");
                }
                out.push(']');
                class_start = None;
            }
            // set operations and nested classes of Rust's syntax
            '[' | '&' | '~' if in_class => {
                out.push('\\');
                out.push(c);
            }
            '$' if !in_class => out.push_str(r"(?=\n?\z)"),
            'i' | 'I' if exact && ignore_case && !in_class && !out.ends_with("(?") => out.push_str("[iİı]"),
            _ => out.push(c),
        }
    }
    out
}

/// `re.escape` for the patterns built from config words.
pub fn escape(s: &str) -> String {
    fancy_regex::escape(s).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_like_python() {
        assert_eq!(splitlines("a\r\nb\n\nc\u{2028}d"), ["a", "b", "", "c", "d"]);
        assert_eq!(splitlines("a\n"), ["a"]);
        assert_eq!(squeeze(" a\u{1f}b\u{a0} c "), "a b c");
        assert_eq!(
            (head("дом", 2), back("дом", 6, 2), forward("дом", 2, 1)),
            ("до", 2, 4)
        );
    }

    #[test]
    fn reprs() {
        let items = [
            "50",
            "O'Neil",
            "'\"",
            "a\\\n\u{1f}\u{a0}\u{200b}\u{e000}Ж🛡",
            "\u{e0001}",
        ];
        assert_eq!(
            repr_list(&items),
            r#"['50', "O'Neil", '\'"', 'a\\\n\x1f\xa0\u200b\ue000Ж🛡', '\U000e0001']"#
        );
    }

    #[test]
    fn numbers_like_python() {
        assert_eq!(
            (int(" 1_0\n"), int("-٣٤"), int("+7")),
            (Some(10), Some(-34), Some(7))
        );
        assert_eq!(
            (int(""), int("1__0"), int("5.0"), int("²")),
            (None, None, None, None)
        );
        assert_eq!(int(&"9".repeat(30)), Some(i64::MAX));
        assert!(is_digits("12") && is_digits("٣²①") && !is_digits("") && !is_digits("½") && !is_digits("1a"));
        // five sets of ten mathematical digits in a row
        assert_eq!(ascii_digits("𝟗𝟘𝟙 a"), "901 a");
    }

    #[test]
    fn word_boundary_after_a_combining_mark() {
        // "й" as и + U+0306: Python sees a boundary before the mark, Rust's own \b does not
        let rx = PyRegex::new(r"\bи\b", true).unwrap();
        assert!(rx.is_match("и\u{306}"));
        assert!(!rx.is_match("ид"));
    }

    #[test]
    fn dollar_allows_one_trailing_newline() {
        let rx = PyRegex::new("^RU$", true).unwrap();
        assert!(rx.is_match("ru\n") && rx.is_match("RU"));
        assert!(!rx.is_match("ru\n\n") && !rx.is_match("RU\nx"));
    }

    #[test]
    fn turkish_i_matches_when_case_is_ignored() {
        assert!(PyRegex::new(r"\bintern\b", true).unwrap().is_match("İNTERN"));
    }
}
