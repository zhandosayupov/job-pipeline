//! Truth gate (`services/truth.py`, spec §2.1): every claim in generated text must match the knowledge base.
//!
//! The claims that matter in a CV summary or a cover letter, taken out by rule:
//!
//! | kind         | example                                | must be                                              |
//! |--------------|----------------------------------------|------------------------------------------------------|
//! | `experience` | 3 years, 5+ лет                        | at most the years of the owner's jobs                |
//! | `year`       | 2019                                   | a role's date, or in a fact or the education         |
//! | `number`     | 35%, 2 billion, 10x                    | in a fact, in any wording of the unit                |
//! | `tech`       | C++, Kubernetes                        | in the KB, unless it is a gap or the employer's      |
//! | `employer`   | "worked at X", "my time at X"          | one of the owner's employers                         |
//! | `title`      | "as a Senior Engineer"                 | a role's title or the headline                       |
//! | `degree`     | B.Sc, PhD, бакалавр                    | in the profile's education                           |
//! | `meta`       | "the provided facts", "as an AI"       | never                                                |
//!
//! Anything unmatched blocks the artifact and goes to the owner.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use jiff::civil::Date;
use jobpipe_core::pystr::{PyRegex, ascii_digits, escape, forward, head, int, is_word, split, strip};
use jobpipe_core::{Error, Result};

use crate::kb::{Kb, RoleKind};
use crate::{Rx, rx, rx_case};

#[rustfmt::skip]
const TECH: [&str; 83] = [
    "C++", "C#", "C", "Rust", "Go", "Golang", "Java", "Kotlin", "Scala", "Python", "JavaScript", "TypeScript",
    "Haskell", "OCaml", "Erlang", "Elixir", "Ruby", "PHP", "Swift", "Lua", "Zig", "Julia", "R", "SQL",
    "Linux", "Kubernetes", "Docker", "Terraform", "Ansible", "AWS", "GCP", "Azure", "Kafka", "RabbitMQ",
    "Redis", "PostgreSQL", "MySQL", "MongoDB", "Cassandra", "ClickHouse", "Elasticsearch", "Spark", "Hadoop",
    "Flink", "Airflow", "gRPC", "Protobuf", "GraphQL", "REST", "CUDA", "OpenMP", "MPI", "FPGA", "Verilog",
    "DPDK", "RDMA", "eBPF", "LLVM", "CMake", "Bazel", "Git", "Grafana", "Prometheus", "PyTorch", "TensorFlow",
    "Pandas", "NumPy", "React", "Angular", "Vue", "Django", "Flask", "FastAPI", "Spring", "Node.js", "perf",
    "Valgrind", "GDB", "Boost", "STL", "Qt", "Solidity", "Nginx",
];

/// One technology, several names: a KB that says "Go" backs "Golang", and the other way round.
const ALIASES: [(&str, &str); 15] = [
    ("golang", "go"),
    ("postgres", "postgresql"),
    ("k8s", "kubernetes"),
    ("js", "javascript"),
    ("ts", "typescript"),
    ("node", "node.js"),
    ("nodejs", "node.js"),
    ("tf", "terraform"),
    ("gcloud", "gcp"),
    ("google cloud", "gcp"),
    ("amazon web services", "aws"),
    ("elastic", "elasticsearch"),
    ("torch", "pytorch"),
    ("c plus plus", "c++"),
    ("cpp", "c++"),
];

/// The one name a technology is compared by.
pub fn canon(tech: &str) -> String {
    let t = strip(tech).to_lowercase();
    match ALIASES.iter().find(|(alias, _)| *alias == t) {
        Some((_, name)) => (*name).to_owned(),
        None => t,
    }
}

static TECH_NAMES: LazyLock<HashSet<String>> = LazyLock::new(|| {
    let aliases = ALIASES.iter().map(|(alias, _)| (*alias).to_owned());
    TECH.iter().map(|t| canon(t)).chain(aliases).collect()
});

/// Case as `re.IGNORECASE` ignores it for an ASCII letter: four other characters count as one.
fn plain(c: char) -> char {
    match c {
        '\u{130}' | '\u{131}' => 'i', // the Turkish ones
        '\u{17f}' => 's',             // the long s
        '\u{212a}' => 'k',            // the Kelvin sign
        c => c.to_ascii_lowercase(),
    }
}

/// The length of `name` at the start of `text`, if it stands there.
fn starts_with(text: &str, name: &str) -> Option<usize> {
    let mut chars = text.chars();
    let same = |c, n: char| {
        if name.len() > 2 {
            plain(c) == plain(n)
        } else {
            c == n
        }
    };
    let found = name.chars().all(|n| chars.next().is_some_and(|c| same(c, n)));
    found.then(|| text.len() - chars.as_str().len())
}

/// Where a technology is named as a word of its own. Names of one or two letters keep their case ("Go", not "go").
fn mentions(sent: &str, name: &str) -> Vec<(usize, usize)> {
    let part = |c: char| is_word(c) || matches!(c, '+' | '#');
    let mut out: Vec<(usize, usize)> = Vec::new();
    let mut before = None;
    for (i, c) in sent.char_indices() {
        let free = !before.replace(c).is_some_and(|b| part(b) || b == '.');
        if let Some(len) = starts_with(&sent[i..], name).filter(|_| free)
            && !sent[i + len..].starts_with(part)
        {
            out.push((i, i + len));
        }
    }
    out
}

// --- about whom ------------------------------------------------------------------------------------------------

/// A sentence about the owner: first person.
static FIRST_PERSON: Rx =
    LazyLock::new(|| rx(r"\b(?:I|I'm|I've|I'd|my|me|mine)\b|(?<!\w)(?:я|мой|моя|моё|мои|мне|меня)(?!\w)"));
/// A technology right after "your"/"ваш" is the employer's.
static THEIRS: Rx =
    LazyLock::new(|| rx(r"(?:\byour|\btheir|\bthe team'?s|\bthe role'?s|\bваш\w*)\W+(?:[\w+#.-]+\W+){0,2}$"));

/// The claim at `start` is about the employer: the sentence has no first person, or a possessive that names them stands
/// right before the word ("your Terraform setup").
fn about_them(sent: &str, start: usize) -> bool {
    !FIRST_PERSON.is_match(sent) || THEIRS.is_match(&sent[..start])
}

// --- honest gaps -----------------------------------------------------------------------------------------------

/// A gap is a negation of using the technology, before it ("I have not used Rust", "no production experience with Go").
/// A negation elsewhere in the sentence ("never doubted my Rust", "in Rust, not Python") exempts nothing.
static GAP: Rx = LazyLock::new(|| {
    rx(concat!(
        r"(?:(?:have|has|had|did)\s?n[o']t\s+(?:yet\s+)?(?:used|worked\s+(?:with|in)|written|shipped)|",
        r"not\s+(?:yet\s+)?(?:used|worked\s+(?:with|in))|never\s+(?:used|worked\s+(?:with|in)|written)|",
        r"nor\s+have\s+I\s+(?:used|worked\s+(?:with|in))|",
        r"no\s+(?:production\s+|commercial\s+|hands-on\s+)?experience\s+(?:with|in)|yet\s+to\s+(?:use|learn)|",
        r"(?:currently\s+)?learning|new\s+to|не\s+работал[аи]?\s+с|не\s+использовал[аи]?|",
        r"(?:нет|не\s+имею|не\s+было)\s+(?:коммерческого\s+|продакшен\s+)?опыта(?:\s+работы)?\s+(?:с|в)|",
        r"не\s+могу\s+(?:гарантировать|похвастаться)|изучаю)",
    ))
});
type Words = LazyLock<HashSet<&'static str>>;
/// What a gap may list after its phrase, besides technologies and names: "... Kubernetes or major cloud providers like
/// AWS, Azure, or GCP in production yet". Any other lower-case word, a verb above all, ends the list.
static LIST_WORDS: Words = LazyLock::new(|| {
    "or and nor any the a other major similar such as like including e.g etc cloud providers provider platforms \
     platform message brokers broker frameworks framework libraries library tools tool databases database stack on \
     technologies technology services systems in with of for production yet professionally either neither \
     или и а также ни с со фреймворк фреймворками фреймворков баз базами данных технологиями технологии такими как \
     продакшене продакшн коммерческой разработке"
        .split(' ')
        .collect()
});
/// A word here ends a gap: a new clause, or the owner speaking again ("I have not used Java, but Rust is daily").
static NOT_LISTED: Words = LazyLock::new(|| {
    "i i'm i've i'd my me mine we our us but however although though whereas while instead only except unlike rather \
     which where because since so я мой моя моё мои мне мы наш наша наши но однако хотя зато кроме только лишь где \
     который которые потому"
        .split(' ')
        .collect()
});
static LIST_TOKEN: Rx = LazyLock::new(|| rx_case(r"\A\s*(?:([,/&()])|(\w(?:[\w+#'’-]|\.(?=\w))*))"));
static GAP_WORD: Rx = LazyLock::new(|| rx_case(r"[\w'’]+"));
/// "no experience with distributed Go": up to three words between, no comma.
static FEW_WORDS: Rx = LazyLock::new(|| rx_case(r"\A[^\w,;:]+(?:[\w+#.-]+[^\w,;:]+){0,3}\Z"));

/// `str.casefold()`, as far as the result can be one of the words above.
pub(crate) fn casefold(s: &str) -> String {
    let lower = s.to_lowercase();
    if lower.is_ascii() {
        return lower;
    }
    [
        ("ß", "ss"),
        ("ſ", "s"),
        ("ς", "σ"),
        ("ﬁ", "fi"),
        ("ﬂ", "fl"),
        ("ﬀ", "ff"),
        ("ﬃ", "ffi"),
        ("ﬄ", "ffl"),
        ("ﬅ", "st"),
        ("ﬆ", "st"),
    ]
    .iter()
    .fold(
        lower,
        |s, (from, to)| if s.contains(from) { s.replace(from, to) } else { s },
    )
}

/// Where the list of a gap that begins at `start` ends.
fn list_end(sent: &str, start: usize) -> usize {
    let mut pos = start;
    while let Some(found) = LIST_TOKEN.captures_iter(&sent[pos..]).next() {
        if let Some((a, b)) = found[2] {
            let word = &sent[pos + a..pos + b];
            let low = casefold(word);
            let stem = low.split('-').next().unwrap_or("");
            let name = word.starts_with(char::is_uppercase) || TECH_NAMES.contains(&canon(stem));
            if NOT_LISTED.contains(low.as_str()) || !(name || LIST_WORDS.contains(low.as_str())) {
                break;
            }
        }
        pos += found[0].map_or(0, |(_, end)| end);
    }
    pos
}

/// The technology at `start` is one the owner says they have not used.
fn gap_at(sent: &str, start: usize) -> bool {
    GAP.find_iter(sent)
        .filter(|(_, end)| *end <= start)
        .any(|(_, end)| {
            let between = &sent[end..start];
            let folded = casefold(between);
            let new_clause = GAP_WORD
                .find_iter(&folded)
                .any(|(a, b)| NOT_LISTED.contains(&folded[a..b]));
            !new_clause && (FEW_WORDS.is_match(between) || start < list_end(sent, end))
        })
}

// --- the name of the job ---------------------------------------------------------------------------------------

static PREVIOUS_ITEM: Rx = LazyLock::new(|| {
    let mut names = TECH;
    names.sort_by_key(|t| std::cmp::Reverse(t.len()));
    let names = names.map(escape).join("|");
    let join = r"\s*(?:[,/]\s*(?:or\b|and\b|или\b|и\b)?|\bor\b|\band\b|\bили\b|\bи\b)\s*$";
    rx(&format!(r"(?<![\w+#.])(?:{names}){join}"))
});

/// Where a list of technologies that ends at the end of `head` begins ("your requirement for Java, Scala").
fn before_list(mut head: &str) -> usize {
    while let Some((start, _)) = PREVIOUS_ITEM.find(head) {
        head = &head[..start];
    }
    head.len()
}

// Naming the job or the employer's stack is not a claim: "the Go Developer role", "позицию Java-разработчика",
// "a Go-centric team". "As a Go developer" stays a claim.
static ROLE_BEFORE: Rx = LazyLock::new(|| {
    rx(r"(?:позици\w*|роль|роли|ваканси\w*|\bposition\s+of|\brole\s+of)\W+(?:[\w+#./-]+\W+){0,3}$")
});
static ARTICLE_BEFORE: Rx = LazyLock::new(|| rx(r"\b(?:the|this|your|their|a|an)\W+(?:[\w+#./-]+\W+){0,3}$"));
static ROLE_AFTER: Rx =
    LazyLock::new(|| rx(r"^(?:\W+[\w+#./-]+){0,4}?\W+(?:role|position|opening|vacancy)\b"));
static THEIR_STACK_AFTER: Rx = LazyLock::new(|| {
    rx(r"^(?:-(?:centric|based|first|heavy|focused))?\s+(?:team|stack|codebase|environment|shop)\b")
});

// --- numbers and the rest --------------------------------------------------------------------------------------

static NUMBER: Rx = LazyLock::new(|| {
    rx_case(concat!(
        r"(?<![\w.])(\d+(?:[.,]\d+)?)[\s‑-]?",
        r"(%|x|×|k|K|M|B|bn|billion|million|thousand|млрд|млн|тыс|times\b|раза?\b|крат\w*)?",
        r"(?![\w.]*\d)",
    ))
});
static EXPERIENCE: Rx = LazyLock::new(|| {
    rx(r"(\d+(?:[.,]5)?)\+?\s*(?:years?|yrs?|лет|года?)\b(?:\s+(?:of\s+)?(?:experience|опыта))?")
});
static YEAR: Rx = LazyLock::new(|| rx_case(r"\b(19[89]\d|20[0-4]\d)\b"));
/// The model talking about its own input: never sent.
static META: Rx =
    LazyLock::new(|| rx(r"provided facts|предоставленн\w+\s+факт|as an AI\b|as a language model"));
static EMPLOYER: Rx = LazyLock::new(|| {
    rx_case(concat!(
        r"(?:worked at|working at|work at|while at|my time at|years at|interned at|",
        r"работал[аи]? в|работаю в)\s+([A-ZА-Я][\w&.\-]*(?:\s+[A-ZА-Я][\w&.\-]*){0,3})",
    ))
});
static TITLE: Rx = LazyLock::new(|| {
    rx_case(concat!(
        r"(?:\bas an?|\bI am an?|\bI'm an?|\bcurrently an?)\s+((?:Senior|Lead|Staff|Principal|Junior|",
        r"Middle|Head|Chief|Senior Staff)\b[\w+#/ ()-]{0,40})",
    ))
});
static DEGREE: Rx = LazyLock::new(|| {
    rx(concat!(
        r"\b(B\.?Sc|BSc|B\.?S\.|Bachelor|M\.?Sc|MSc|M\.?S\.|Master|Ph\.?D|PhD|MBA|бакалавр\w*|",
        r"магистр\w*|кандидат наук)\b",
    ))
});
static SENTENCE_END: Rx = LazyLock::new(|| rx_case(r"(?<=[.!?])\s+|\n+"));

/// The value of what `NUMBER` and `EXPERIENCE` take for a number.
fn float(s: &str) -> f64 {
    let number = ascii_digits(s).replace(',', ".").parse();
    number.expect("the pattern takes digits with one separator")
}

/// The same amount in any wording has one key: "4.5x", "4,5 раза" and "4.5 times", or "2B" and "2 billion".
fn number_key(value: &str, unit: Option<&str>) -> String {
    let unit = unit.unwrap_or("").to_lowercase();
    let scale = match unit.as_str() {
        "%" => "%",
        "x" | "×" | "times" => "x",
        u if u.starts_with("раз") || u.starts_with("крат") => "x",
        "k" | "thousand" | "тыс" => "e3",
        "m" | "million" | "млн" => "e6",
        "b" | "bn" | "billion" | "млрд" => "e9",
        _ => "",
    };
    format!("{}{scale}", float(value))
}

struct Number<'a> {
    start: usize,
    text: &'a str,
    value: &'a str,
    unit: Option<&'a str>,
}

impl Number<'_> {
    fn key(&self) -> String {
        number_key(self.value, self.unit)
    }
}

fn numbers(text: &str) -> impl Iterator<Item = Number<'_>> {
    NUMBER.captures_iter(text).filter_map(move |c| {
        let (start, end) = c[0]?;
        Some(Number {
            start,
            text: strip(&text[start..end]),
            value: c[1].map(|(a, b)| &text[a..b])?,
            unit: c[2].map(|(a, b)| &text[a..b]),
        })
    })
}

/// The year and month of YYYY-MM; `month` stands in when there is only a year.
fn year_month(date: &str, month: i64) -> Result<(i64, i64)> {
    let part = |from, to| &date[forward(date, 0, from)..forward(date, 0, to)];
    let month = match part(5, 7) {
        "" => Some(month),
        m => int(m),
    };
    int(part(0, 4))
        .zip(month)
        .ok_or_else(|| Error::Config(format!("kb/facts.yaml: a role's date is not YYYY-MM: {date:?}")))
}

/// Work experience in years, rounded to the half: the months of all jobs, overlaps counted once. Projects do not count.
pub fn experience_years(kb: &Kb, today: Date) -> Result<f64> {
    let mut months = HashSet::new();
    for role in kb.roles.iter().filter(|r| r.kind == RoleKind::Job) {
        let (mut y, mut m) = year_month(&role.start, 1)?;
        let end = match role.end.as_deref().filter(|e| !e.is_empty()) {
            Some(end) => year_month(end, 12)?,
            None => (today.year().into(), today.month().into()),
        };
        if m > 12 && y < end.0 {
            return Err(Error::Config(format!(
                "kb/facts.yaml: no such month: {:?}",
                role.start
            )));
        }
        while (y, m) <= end {
            months.insert((y, m));
            (y, m) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
        }
    }
    Ok((months.len() as f64 / 12.0 * 2.0).round_ties_even() / 2.0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    /// `experience`, `year`, `number`, `tech`, `meta`, `employer`, `title` or `degree`.
    pub kind: &'static str,
    pub text: String,
    pub ok: bool,
    /// The fact that proves a number.
    pub fact_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TruthReport {
    pub claims: Vec<Claim>,
}

impl TruthReport {
    pub fn unmatched(&self) -> impl Iterator<Item = &Claim> {
        self.claims.iter().filter(|c| !c.ok)
    }

    pub fn ok(&self) -> bool {
        self.unmatched().next().is_none()
    }

    fn add(&mut self, kind: &'static str, text: &str, ok: bool) {
        self.add_fact(kind, text, ok, None);
    }

    /// The same claim said twice is one claim.
    fn add_fact(&mut self, kind: &'static str, text: &str, ok: bool, fact_id: Option<&String>) {
        let low = text.to_lowercase();
        let same = |c: &Claim| c.kind == kind && c.ok == ok && c.text.to_lowercase() == low;
        if !self.claims.iter().any(same) {
            self.claims.push(Claim {
                kind,
                text: text.to_owned(),
                ok,
                fact_id: fact_id.cloned(),
            });
        }
    }
}

/// What generated text may be about besides the owner.
#[derive(Debug, Clone, Copy, Default)]
pub struct Context<'a> {
    /// Text it may quote freely. The first is the company's name and the second the job's title: a letter says "the C++
    /// role at IMC" without claiming anything.
    pub allowed: &'a [&'a str],
    /// The posting: its stack and numbers may be named in a sentence about the employer.
    pub job_text: &'a str,
}

pub struct TruthGate {
    numbers: HashMap<String, String>,
    years: HashSet<String>,
    tech: HashSet<String>,
    employers: Vec<String>,
    titles: Vec<String>,
    /// In lower case and without dots.
    education: String,
    experience_years: f64,
    job: String,
    company: Option<PyRegex>,
    job_title: String,
    extra: String,
}

impl TruthGate {
    /// Fails on a role whose date cannot be read: nothing passes a gate that does not know the owner's years.
    pub fn new(kb: &Kb, about: Context, today: Date) -> Result<Self> {
        let education = kb.profile.education_lines().join(" ");
        let mut known = HashMap::new();
        let mut years: HashSet<String> = kb
            .roles
            .iter()
            .flat_map(|r| [Some(&r.start), r.end.as_ref()])
            .flatten()
            .map(|date| head(date, 4).to_owned())
            .collect();
        let facts = kb
            .facts
            .iter()
            .flat_map(|f| f.wordings().map(move |w| (w, f.id.as_str())));
        for (text, id) in facts.chain([(education.as_str(), "profile.education")]) {
            for n in numbers(text) {
                known.entry(n.key()).or_insert_with(|| id.to_owned());
            }
            years.extend(YEAR.first_groups(text).map(str::to_owned));
        }
        let company = strip(about.allowed.first().unwrap_or(&""));
        let company = (company.chars().count() > 2).then(|| rx(&escape(company)));
        let titles = kb.roles.iter().map(|r| &r.title).chain([&kb.profile.headline]);
        Ok(Self {
            numbers: known,
            years,
            tech: kb.technologies().map(canon).collect(),
            employers: kb.roles.iter().map(|r| r.employer.to_lowercase()).collect(),
            titles: titles
                .filter(|t| !t.is_empty())
                .map(|t| t.to_lowercase())
                .collect(),
            education: education.to_lowercase().replace('.', ""),
            experience_years: experience_years(kb, today)?,
            job: about.job_text.to_lowercase(),
            company,
            job_title: about.allowed.get(1).unwrap_or(&"").to_lowercase(),
            extra: about.allowed.join(" ").to_lowercase(),
        })
    }

    /// This mention of a technology the owner does not have claims nothing: the employer's, an honest gap, or the name
    /// of the job.
    fn tech_ok(&self, sent: &str, (start, end): (usize, usize), name: &str) -> bool {
        let (before, after) = (&sent[..start], &sent[end..]);
        let name = name.to_lowercase();
        if self.job.contains(&name)
            && (about_them(sent, start)
                || about_them(sent, before_list(before))
                || THEIR_STACK_AFTER.is_match(after) && ARTICLE_BEFORE.is_match(before))
        {
            return true;
        }
        let names_the_job = self.job_title_names(&name)
            && (ROLE_BEFORE.is_match(before)
                || ARTICLE_BEFORE.is_match(before) && ROLE_AFTER.is_match(after));
        names_the_job || gap_at(sent, start)
    }

    fn job_title_names(&self, name: &str) -> bool {
        let part = |c: char| is_word(c) || matches!(c, '+' | '#');
        self.job_title.match_indices(name).any(|(i, _)| {
            !self.job_title[..i].ends_with(part) && !self.job_title[i + name.len()..].starts_with(part)
        })
    }

    /// The sentence with the company's name blanked: "the role at Grafana Labs" names the employer, not Grafana.
    fn without_company<'a>(&self, sent: &'a str) -> Cow<'a, str> {
        let Some(company) = &self.company else {
            return sent.into();
        };
        let (mut out, mut from) = (String::new(), 0);
        for (a, b) in company.find_iter(sent) {
            out.push_str(&sent[from..a]);
            out.extend(sent[a..b].chars().map(|_| ' '));
            from = b;
        }
        if from == 0 {
            return sent.into();
        }
        out.push_str(&sent[from..]);
        out.into()
    }

    pub fn check(&self, text: &str) -> TruthReport {
        // hyphens a model types that look like "-" ("Go‑centric", "4,5‑раз")
        let text = text.replace(['\u{2010}', '\u{2011}', '\u{2012}'], "-");
        let mut report = TruthReport::default();
        let sentences = SENTENCE_END.split(&text);
        for sent in sentences.into_iter().filter(|s| !strip(s).is_empty()) {
            self.check_sentence(sent, &mut report);
        }
        report
    }

    fn check_sentence(&self, sent: &str, report: &mut TruthReport) {
        for c in EXPERIENCE.captures_iter(sent) {
            let text = |i: usize| c[i].map_or("", |(a, b)| &sent[a..b]);
            report.add(
                "experience",
                text(0),
                float(text(1)) <= self.experience_years + 0.01,
            );
        }
        for y in YEAR.first_groups(sent) {
            report.add("year", y, self.years.contains(y));
        }
        // the two above are not numbers any more
        let rest = YEAR.replace(&EXPERIENCE.replace(sent, " "), " ");
        for n in numbers(&rest) {
            if n.unit.is_none_or(str::is_empty) && n.value.chars().count() == 1 {
                continue; // "one", "2 teams": bare single digits are too noisy to gate on
            }
            let fact = self.numbers.get(&n.key());
            let ok = fact.is_some()
                || self.extra.contains(&n.text.to_lowercase())
                || self.job.contains(n.value) && about_them(&rest, n.start);
            report.add_fact("number", n.text, ok, fact);
        }
        let named = self.without_company(sent);
        for name in TECH {
            let found = mentions(&named, name);
            if !found.is_empty() {
                // every mention has to hold, not only the first
                let ok =
                    self.tech.contains(&canon(name)) || found.iter().all(|m| self.tech_ok(&named, *m, name));
                report.add("tech", name, ok);
            }
        }
        for (a, b) in META.find_iter(sent) {
            report.add("meta", &sent[a..b], false);
        }
        for org in EMPLOYER.first_groups(sent) {
            let org = strip(org).trim_end_matches(['.', ',']);
            let low = org.to_lowercase();
            let ok = |e: &String| low.starts_with(e.as_str()) || e.starts_with(&low);
            report.add("employer", org, self.employers.iter().any(ok));
        }
        for title in TITLE.first_groups(sent) {
            let low = title.to_lowercase();
            let ok = |t: &String| split(&low).take(2).all(|word| t.contains(word));
            report.add("title", strip(title), self.titles.iter().any(ok));
        }
        for degree in DEGREE.first_groups(sent) {
            let low = degree.to_lowercase().replace('.', "");
            report.add("degree", degree, self.education.contains(head(&low, 3)));
        }
    }
}
