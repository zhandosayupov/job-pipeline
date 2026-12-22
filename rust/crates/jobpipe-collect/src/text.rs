//! Text helpers for postings (`services/text.py`): fingerprints, language, salary, visa, remote and experience signals.
//! No match means None, never a guess. The patterns are copies of the Python ones; `tests/test_rust_golden.py` and
//! `tests/golden.rs` hold both versions to the same answers.

use std::sync::LazyLock;

use jobpipe_core::pystr::{PyRegex, back, forward, head, is_space, is_word, split, squeeze, strip};
use unicode_normalization::UnicodeNormalization;

type Rx = LazyLock<PyRegex>;

fn rx(pattern: &str) -> PyRegex {
    PyRegex::new(pattern, true).expect("a valid built-in pattern")
}

fn rx_case(pattern: &str) -> PyRegex {
    PyRegex::new(pattern, false).expect("a valid built-in pattern")
}

pub fn clip(text: &str, n: usize) -> String {
    if head(text, n).len() == text.len() {
        return text.to_owned();
    }
    format!("{}…", head(text, n - 1).trim_end_matches(is_space))
}

// --- identity --------------------------------------------------------------------------------------------------

fn norm(s: &str) -> String {
    let lower = s.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut gap = false;
    for c in lower.nfkc() {
        if is_word(c) || matches!(c, '+' | '#') {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.push(c);
        } else {
            gap = true;
        }
    }
    out
}

const COMPANY_SUFFIXES: [&str; 13] = [
    "inc",
    "llc",
    "ltd",
    "gmbh",
    "bv",
    "ag",
    "sa",
    "plc",
    "corp",
    "corporation",
    "co",
    "limited",
    "technologies",
];

pub fn norm_company(name: &str) -> String {
    let mut s = norm(&name.replace('.', "")); // "B.V." -> "bv", so the suffix rule sees it
    loop {
        let cut = COMPANY_SUFFIXES
            .iter()
            .filter_map(|suffix| s.strip_suffix(suffix))
            .find(|rest| !rest.chars().next_back().is_some_and(is_word))
            .map(|rest| strip(rest).len());
        match cut {
            Some(len) => s.truncate(len),
            None => return s,
        }
    }
}

/// First place name of a location: `Amsterdam, Netherlands` -> `amsterdam`.
fn city_of(location: &str) -> String {
    let end = location.find([',', ';', '/', '|', '(']).unwrap_or(location.len());
    let end = location.find(" - ").map_or(end, |dash| end.min(dash));
    norm(&location[..end])
}

/// Identity of a vacancy across sources: company|title|city.
pub fn fingerprint(company: &str, title: &str, location: Option<&str>) -> String {
    format!(
        "{}|{}|{}",
        norm_company(company),
        norm(title),
        city_of(location.unwrap_or(""))
    )
}

pub fn detect_lang(text: &str) -> &'static str {
    let (mut letters, mut cyrillic) = (0u32, 0u32);
    for c in text.chars().take(3000) {
        // a word character that is neither a decimal digit nor `_`
        if is_word(c) && c != '_' && !is_decimal(c) {
            letters += 1;
        }
        cyrillic += u32::from(matches!(c, 'а'..='я' | 'А'..='Я' | 'ё' | 'Ё' | '\u{1c80}'..='\u{1c86}'));
    }
    if letters > 0 && f64::from(cyrillic) / f64::from(letters) > 0.3 {
        "ru"
    } else {
        "en"
    }
}

fn is_decimal(c: char) -> bool {
    static DECIMAL: Rx = LazyLock::new(|| rx_case(r"\d"));
    c.is_ascii_digit() || (!c.is_ascii() && c.is_numeric() && DECIMAL.is_match(c.encode_utf8(&mut [0; 4])))
}

// --- signals ---------------------------------------------------------------------------------------------------

static SALARY: Rx = LazyLock::new(|| {
    rx_case(concat!(
        r"(?:(?:€|\$|£|₸|EUR|USD|GBP|CHF|KZT|RUB|руб)\s?\d[\d\s,.]*(?:k|K|000)?(?:\s?(?:-|–|to|до)\s?(?:€|\$|£|₸)?\s?\d[\d\s,.]*(?:k|K)?)?",
        r"(?:\s?(?:€|EUR|USD|GBP|CHF|KZT|₸|руб\.?))?",
        r"|\d[\d\s,.]*(?:k|K)?\s?(?:-|–|to|до)\s?\d[\d\s,.]*(?:k|K)?\s?(?:€|EUR|USD|\$|GBP|£|CHF|KZT|₸|руб\.?))"
    ))
});
static SALARY_RANGE: Rx = LazyLock::new(|| rx_case(r"\d\s?(?:-|–|to|до)\s?\D{0,3}\d"));
static THOUSANDS: Rx = LazyLock::new(|| rx_case(r"\d\s?[kK](?![a-zA-Z])|\d{2,3}[\s,.]\d{3}|\d{5,}"));

/// A salary-looking amount: a range, or one figure in thousands. A lone small number ("$17.5") is not a salary.
pub fn salary_text(text: &str) -> Option<String> {
    let found = SALARY.find_iter(text).map(|(a, b)| squeeze(&text[a..b]));
    found
        .into_iter()
        .find(|s| SALARY_RANGE.is_match(s) || THOUSANDS.is_match(s))
}

const VISA_WORDS: &str = r"(?:visa|sponsorship|sponsor|work permit|визов\w*|виз[ауы]?|спонсор\w*)";
static VISA_NEG: LazyLock<[PyRegex; 4]> = LazyLock::new(|| {
    [
        rx(&format!(
            r"\b(?:no|not|unable|cannot|can't|won't|don't|do not|does not|without|unfortunately|не|нет|без)\b[^.\n]{{0,40}}{VISA_WORDS}"
        )),
        rx(&format!(
            r"{VISA_WORDS}[^.\n]{{0,40}}\b(?:is |are )?(?:not available|not provided|not possible|not offered|не предоставля\w*|не оформля\w*)"
        )),
        rx(
            r"\b(?:must|need to|required to) (?:already )?(?:have|hold|possess) (?:the )?(?:right|authori[sz]ation) to work",
        ),
        rx(r"\bright to work in [a-z ]+ (?:is )?required\b"),
    ]
});
static VISA_POS: Rx = LazyLock::new(|| {
    rx(concat!(
        r"\b(?:visa sponsorship(?! is not| not)|we (?:will |can |do )?sponsor|",
        r"sponsor(?:ship)? (?:is )?(?:available|provided|offered)|",
        r"(?:blue card|skilled worker visa|highly skilled migrant|kennismigrant|h-?1b) (?:sponsorship|support)|",
        r"помо\w+ с визой|оформ\w+ виз\w*|визовая поддержка)"
    ))
});
static RELOCATION: Rx = LazyLock::new(|| {
    rx(concat!(
        r"\b(?:relocation (?:package|support|assistance|bonus)|relocate you|help (?:you )?relocate|",
        r"релокаци\w*|помощь с переездом)"
    ))
});

/// `explicit`, `no` or `relocation_only`, with the words it was read from.
pub fn visa_signal(text: &str) -> Option<(&'static str, String)> {
    for rx in VISA_NEG.iter() {
        for (a, b) in rx.find_iter(text) {
            // export-control boilerplate talks about licences, not visas
            let window = text[back(text, a, 160)..forward(text, b, 80)].to_lowercase();
            if !window.contains("export") && !window.contains("licen") {
                return Some(("no", evidence(text, a, b)));
            }
        }
    }
    let found = |rx: &PyRegex, signal| rx.find(text).map(|(a, b)| (signal, evidence(text, a, b)));
    found(&VISA_POS, "explicit").or_else(|| found(&RELOCATION, "relocation_only"))
}

fn evidence(text: &str, a: usize, b: usize) -> String {
    let line = text[..a].rfind('\n').map_or(0, |i| i + 1);
    let start = line.max(back(text, a, 80));
    split(&text[start..forward(text, b, 80)])
        .take(15)
        .collect::<Vec<_>>()
        .join(" ")
}

static REMOTE: Rx = LazyLock::new(|| {
    rx(r"\b(?:remote|fully remote|work from anywhere|distributed team|удал[её]нн\w*|удаленка|remote-first)\b")
});
static ONSITE: Rx = LazyLock::new(|| rx(r"\b(?:on-?site only|office only|no remote|в офисе|офис)\b"));

pub fn remote_signal(text: &str) -> Option<&'static str> {
    if REMOTE.is_match(text) {
        Some("remote")
    } else if ONSITE.is_match(text) {
        Some("onsite")
    } else {
        None
    }
}

// --- required experience ---------------------------------------------------------------------------------------

const NUMBER_WORDS: [(&str, i64); 12] = [
    ("one", 1),
    ("two", 2),
    ("three", 3),
    ("four", 4),
    ("five", 5),
    ("six", 6),
    ("seven", 7),
    ("eight", 8),
    ("nine", 9),
    ("ten", 10),
    ("twelve", 12),
    ("fifteen", 15),
];
static YEARS: LazyLock<[PyRegex; 8]> = LazyLock::new(|| {
    const N: &str = r"(\d{1,2}|one|two|three|four|five|six|seven|eight|nine|ten|twelve|fifteen)";
    [
        rx(&[N, r"\s*(?:\+|plus)?\s*(?:-|–|to)?\s*(?:\d{1,2}\s*)?\+?\s*(?:years?|yrs?)['’]?\s*(?:of\s+)?(?:[\w+#./]+[\s,/-]+){0,5}?(?:experience|exp\b|industry|professional|hands-on|in\s+(?:software|c\+\+|backend|development|engineering|production|a\s+similar))"].concat()),
        rx(&[r"(?:at\s+least|minimum\s+(?:of\s+)?|min\.?\s+)\s*", N, r"\s*\+?\s*(?:years?|yrs?)"].concat()),
        rx(&[r"(?:over|more\s+than)\s*", N, r"\s*\+?\s*(?:years?|yrs?)['’]?\s*(?:of\s+)?(?:[\w+#./]+[\s,/-]+){0,3}?(?:experience|exp\b|professional|industry|hands-on)"].concat()),
        rx(&[r"experience\s*(?:of|:|-|–)?\s*", N, r"\s*\+?\s*(?:years?|yrs?)"].concat()),
        rx(&[N, r"\s*\+\s*(?:years?|yrs?)['’]?\s+(?:of|with|in|building|developing|writing|working)\s+(?!the\b|business|operation|the\s+market)"].concat()),
        rx(r"опыт\w*[^.\n]{0,60}?(?:от|не\s+менее|более|свыше|больше)\s*(\d{1,2})(?:-?х)?\s*(?:\+\s*)?(?:лет|года?)"),
        rx(r"(?:от|не\s+менее|более|свыше)\s*(\d{1,2})(?:-?х)?\s*(?:лет|года?)[^.\n]{0,40}?опыт"),
        rx(r"(\d{1,2})\s*\+\s*(?:лет|года?)[^.\n]{0,30}?опыт"),
    ]
});
static PREFERRED: Rx = LazyLock::new(|| {
    rx(
        r"prefer|nice to have|bonus|\b(?:a|big|huge)\s+plus\b|ideally|desirable|будет плюсом|желательно|преимущество",
    )
});

fn number(s: &str) -> Option<i64> {
    // digits of other scripts are not read: unknown stays null
    s.parse().ok().or_else(|| {
        NUMBER_WORDS
            .iter()
            .find(|(w, _)| s.eq_ignore_ascii_case(w))
            .map(|(_, n)| *n)
    })
}

/// Years of experience a posting requires: the largest stated number up to 20, lines marked as preferred left out.
pub fn required_years(text: &str) -> Option<i64> {
    sentences(text, ".;!?", true)
        .into_iter()
        .filter(|line| line.bytes().any(|b| !b.is_ascii()) || may_name_years(line))
        .filter(|line| !PREFERRED.is_match(line))
        .flat_map(|line| {
            YEARS
                .iter()
                .flat_map(move |rx| rx.first_groups(line).filter_map(number))
        })
        .filter(|n| (1..=20).contains(n))
        .max()
}

/// Every pattern needs "year" or "yr" (or Cyrillic): most lines are settled without running eight of them.
fn may_name_years(line: &str) -> bool {
    line.as_bytes()
        .windows(2)
        .any(|w| w.eq_ignore_ascii_case(b"ye") || w.eq_ignore_ascii_case(b"yr"))
}

/// Splits at line breaks and at white space after one of `marks`. `newline_first`: at a line break that follows a mark,
/// only the line breaks belong to the split (`\n+|(?<=[.;!?])\s+`), else all the white space does.
fn sentences<'a>(text: &'a str, marks: &str, newline_first: bool) -> Vec<&'a str> {
    let (mut out, mut start, mut prev) = (Vec::new(), 0, ' ');
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let after_mark = i > 0 && marks.contains(prev) && is_space(c);
        prev = c;
        if c != '\n' && !after_mark {
            continue;
        }
        out.push(&text[start..i]);
        let whole = after_mark && !(newline_first && c == '\n');
        start = i + c.len_utf8();
        while let Some((j, n)) = chars.next_if(|(_, n)| if whole { is_space(*n) } else { *n == '\n' }) {
            start = j + n.len_utf8();
            prev = n;
        }
    }
    out.push(&text[start..]);
    out
}

// --- excerpt ---------------------------------------------------------------------------------------------------

static PRIORITY: LazyLock<[PyRegex; 5]> = LazyLock::new(|| {
    [
        rx(r"visa|sponsor|relocat|work permit|виз|релокац|переезд"),
        rx(r"remote|anywhere|timezone|time zone|удал[её]н|часов\w* пояс"),
        rx(r"\b\d+\+?\s*(?:years|yrs|лет|года)\b|senior|junior|middle|mid-level|сеньор|мидл|джун"),
        rx(r"c\+\+|rust|golang|\bgo\b|java\b|python|linux|low[- ]latency|distributed|kubernetes"),
        rx(r"salary|compensation|€|\$|£|₸|зарплат|оклад|вилка"),
    ]
});

/// At most `limit` characters: sentences about visa, remote, level, stack and salary first, in the text's order.
pub fn excerpt(text: &str, limit: usize) -> String {
    let all: Vec<&str> = sentences(text, ".!?", false)
        .into_iter()
        .map(strip)
        .filter(|s| s.chars().nth(2).is_some())
        .collect();
    let mut order: Vec<usize> = Vec::new();
    for rx in PRIORITY.iter() {
        order.extend((0..all.len()).find(|i| !order.contains(i) && rx.is_match(all[*i])));
    }
    let rest: Vec<usize> = (0..all.len()).filter(|i| !order.contains(i)).collect();
    order.extend(rest);
    let (mut picked, mut size) = (Vec::new(), 0);
    for i in order {
        let len = all[i].chars().count() + 1;
        if size + len <= limit {
            picked.push(i);
            size += len;
        }
    }
    picked.sort_unstable();
    picked.into_iter().map(|i| all[i]).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity() {
        let a = fingerprint(
            "IMC Trading B.V.",
            "C++ Software Engineer",
            Some("Amsterdam, Netherlands"),
        );
        assert_eq!(a, "imc trading|c++ software engineer|amsterdam");
        assert_eq!(norm_company("Acme Technologies Co., Ltd."), "acme");
        assert_eq!(norm_company("Disco"), "disco");
    }

    #[test]
    fn splitting_follows_the_two_patterns() {
        assert_eq!(sentences("a. \n b\n\nc", ".", true), ["a.", "b", "c"]);
        assert_eq!(sentences("a.\n b", ".", true), ["a.", " b"]);
        assert_eq!(sentences("a.\n b", ".", false), ["a.", "b"]);
    }
}
