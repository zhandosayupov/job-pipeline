//! The CV as LaTeX from the template and the chosen facts, and as a PDF when tectonic is installed
//! (`services/render.py`). Content comes only from the knowledge base and the tailoring plan (ADR 0008). The page limit
//! is kept by dropping the least relevant bullets until the PDF has one page.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use jobpipe_core::pystr::{PyRegex, head, split, strip};
use jobpipe_core::{Error, Result};

use crate::kb::{Education, FactKind, Kb, Role, RoleKind};

/// Part of the binary, so an install cannot miss it. Python reads the same file from the checkout.
const TEMPLATE: &str = include_str!("../../../../templates/cv.tex");
const COMPILE_TIMEOUT: Duration = Duration::from_secs(180);
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const ACRONYMS: [&str; 10] = ["ci", "ml", "ai", "api", "sql", "ui", "qa", "os", "hft", "cd"];

fn regex(pattern: &str) -> PyRegex {
    PyRegex::new(pattern, false).expect("a valid pattern")
}

static BOLD: LazyLock<PyRegex> = LazyLock::new(|| regex(r"\*\*(.+?)\*\*"));
/// "2x", "4.5x" -> 2×, 4.5×
static TIMES: LazyLock<PyRegex> = LazyLock::new(|| regex(r"(\d)x(?=[\s.,;:)]|$)"));
static NOT_PHONE: LazyLock<PyRegex> = LazyLock::new(|| regex(r"[^\d+]"));
static KZ_PHONE: LazyLock<PyRegex> = LazyLock::new(|| regex(r"^\+7\d{10}\Z"));
static LOG_PAGES: LazyLock<PyRegex> = LazyLock::new(|| regex(r"Output written on .*?\((\d+) pages?"));
static TREE_PAGES: LazyLock<PyRegex> = LazyLock::new(|| regex(r"/Type\s*/Pages\b[^>]*?/Count\s+(\d+)"));
static ONE_PAGE: LazyLock<PyRegex> = LazyLock::new(|| regex(r"/Type\s*/Page\b"));

#[derive(Debug, Clone, Default)]
pub struct CvContent {
    pub summary: String,
    /// (fact id, wording), the most relevant first
    pub bullets: Vec<(String, String)>,
    pub skills_order: Vec<String>,
}

pub fn tex_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str(r"\textbackslash{}"),
            '~' => out.push_str(r"\textasciitilde{}"),
            '^' => out.push_str(r"\textasciicircum{}"),
            '&' | '%' | '$' | '#' | '_' | '{' | '}' => out.extend(['\\', c]),
            _ => out.push(c),
        }
    }
    out
}

/// "2023-04" -> "April 2023", "2023" -> "2023", nothing -> "present".
fn month(ym: Option<&str>) -> Result<String> {
    let Some(ym) = full(ym) else {
        return Ok("present".into());
    };
    if ym.chars().count() == 4 {
        return Ok(ym.to_owned());
    }
    head(ym, 7)
        .split_once('-')
        .and_then(|(y, m)| Some((y, strip(m).parse::<usize>().ok().filter(|m| *m <= 12)?)))
        // month 00 is December, as Python's index -1
        .map(|(y, m)| format!("{} {y}", MONTHS[(m + 11) % 12]))
        .ok_or_else(|| Error::Invalid(format!("knowledge base: {ym:?} is not YYYY-MM or YYYY")))
}

fn span(start: Option<&str>, end: Option<&str>) -> Result<String> {
    match full(start) {
        Some(_) => Ok(format!("{} - {}", month(start)?, month(end)?)),
        None => Ok(String::new()),
    }
}

fn full(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.is_empty())
}

/// Replaces every match by what `with` makes of group 1.
fn rewrite(re: &PyRegex, text: &str, with: impl Fn(&str) -> String) -> String {
    let (mut out, mut from) = (String::with_capacity(text.len()), 0);
    for groups in re.captures_iter(text) {
        if let (Some((a, b)), Some((c, d))) = (groups[0], groups[1]) {
            out.push_str(&text[from..a]);
            out.push_str(&with(&text[c..d]));
            from = b;
        }
    }
    out.push_str(&text[from..]);
    out
}

/// Escaped, then `**bold**` (allowed in fact wordings) as \textbf.
fn tex(s: &str) -> String {
    let out = rewrite(&BOLD, &tex_escape(s), |t| format!(r"\textbf{{{t}}}"));
    rewrite(&TIMES, &out, |digit| format!(r"{digit}$\times$"))
}

fn items<S: AsRef<str>>(lines: &[S]) -> String {
    let rows: Vec<String> = lines
        .iter()
        .map(|l| format!(r"\item {}", tex(l.as_ref())))
        .collect();
    format!("\\begin{{itemize}}\n{}\n\\end{{itemize}}", rows.join("\n"))
}

fn short_link(url: &str) -> &str {
    let bare = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    bare.map_or(url, |u| u.strip_prefix("www.").unwrap_or(u))
        .trim_end_matches('/')
}

fn group_name(g: &str) -> String {
    let spaced = g.replace('_', " ");
    let words: Vec<Cow<str>> = split(&spaced)
        .map(|w| {
            if ACRONYMS.contains(&w.to_lowercase().as_str()) {
                w.to_uppercase().into()
            } else {
                w.into()
            }
        })
        .collect();
    let out = words.join(" ");
    let first = head(&out, 1);
    first.to_uppercase() + &out[first.len()..]
}

/// +7XXXXXXXXXX -> +7 XXX XXX XX XX (Kazakhstan, Russia); other numbers as written.
fn phone(p: &str) -> String {
    let digits = NOT_PHONE.replace(p, "");
    if !KZ_PHONE.is_match(&digits) {
        return p.to_owned();
    }
    let d: Vec<char> = digits.chars().collect();
    [2..5, 5..8, 8..10, 10..12]
        .into_iter()
        .fold("+7".to_owned(), |out, r| {
            out + " " + &d[r].iter().collect::<String>()
        })
}

fn joined<S: AsRef<str>>(parts: &[S]) -> String {
    let parts: Vec<String> = parts.iter().map(|p| tex_escape(p.as_ref())).collect();
    parts.join(", ")
}

/// The LaTeX of one CV. An error only for a date the knowledge base wrote in another form.
pub fn build_tex(kb: &Kb, content: &CvContent) -> Result<String> {
    build_from(&TEMPLATE.replace("\r\n", "\n"), kb, content)
}

fn build_from(template: &str, kb: &Kb, content: &CvContent) -> Result<String> {
    let mut by_role: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut general: Vec<(FactKind, &str, &str)> = Vec::new();
    for (id, wording) in &content.bullets {
        // a wording of an unknown fact belongs to no role, so it is never shown
        match kb.fact(id).map(|f| (f.role.as_deref(), f)) {
            Some((Some(role), _)) => by_role.entry(role).or_default().push(wording),
            Some((None, f)) => general.push((f.kind, id, wording)),
            None => {}
        }
    }
    let of_kind = |kind| general.iter().filter(move |(k, _, _)| *k == kind);

    let mut newest_first: Vec<&Role> = kb.roles.iter().collect();
    let key = |r: &Role| {
        (
            full(r.end.as_deref()).unwrap_or("9999").to_owned(),
            r.start.clone(),
        )
    };
    newest_first.sort_by_key(|r| std::cmp::Reverse(key(r)));
    let (mut jobs, mut projects) = (Vec::new(), Vec::new());
    for r in newest_first {
        if let Some(bullets) = by_role.get(r.id.as_str()) {
            let to = if r.kind == RoleKind::Job {
                &mut jobs
            } else {
                &mut projects
            };
            to.push(role_block(r, bullets)?);
        }
    }
    let loose: Vec<&str> = of_kind(FactKind::Project).map(|(_, _, w)| *w).collect();
    if !loose.is_empty() {
        projects.push(items(&loose));
    }

    let awards = of_kind(FactKind::Award)
        .map(|(_, id, w)| {
            let date = kb.fact(id).and_then(|f| f.date.as_deref()).unwrap_or("");
            format!(r"\cventry{{{}}}{{{}}}", tex(w), tex_escape(date))
        })
        .collect();
    let mut education = education(kb)?;
    if !kb
        .profile
        .education
        .iter()
        .any(|e| matches!(e, Education::School(_)))
    {
        // an old-style knowledge base: education facts as lines
        education.extend(of_kind(FactKind::Education).map(|(_, _, w)| tex(w) + r"\par"));
    }

    let sections: Vec<String> = [
        ("Experience", jobs),
        ("Projects", projects),
        ("Achievements", awards),
        ("Education", education),
        ("Skills", skills(kb, &content.skills_order)),
    ]
    .into_iter()
    .filter(|(_, body)| !body.is_empty())
    .map(|(title, body)| format!("\\cvsection{{{title}}}\n{}", body.join("\n")))
    .collect();

    let p = &kb.profile;
    let line = |s: &str| {
        if s.is_empty() {
            String::new()
        } else {
            tex_escape(s) + r"\par"
        }
    };
    let summary = if content.summary == p.headline {
        ""
    } else {
        &content.summary
    };
    Ok(substitute(
        template,
        &[
            ("name", &tex_escape(&p.name)),
            ("headline", &line(&p.headline)),
            ("contact", &contact(kb)),
            ("summary", &line(summary)),
            ("sections", &sections.join("\n")),
        ],
    ))
}

fn contact(kb: &Kb) -> String {
    let p = &kb.profile;
    let phone = full(p.phone.as_deref()).map(phone);
    let first: Vec<&str> = [p.location.as_deref(), phone.as_deref(), p.email.as_deref()]
        .into_iter()
        .filter_map(full)
        .collect();
    let mut second: Vec<Cow<str>> = p.links.0.iter().map(|(_, u)| short_link(u).into()).collect();
    if let Some(r) = full(p.relocation.as_deref()) {
        second.push(format!("Open to relocation: {r}").into());
    }
    let line = |parts: Vec<String>| (!parts.is_empty()).then(|| parts.join(r"\sep ") + r"\par");
    let lines = [
        line(first.iter().map(|s| tex_escape(s)).collect()),
        line(second.iter().map(|s| tex_escape(s)).collect()),
    ];
    lines.into_iter().flatten().collect::<Vec<_>>().join("\n")
}

fn role_block(r: &Role, bullets: &[&str]) -> Result<String> {
    let mut head = format!(r"\textbf{{{}}}", tex_escape(&r.employer));
    if r.kind == RoleKind::Project {
        if !r.stack.is_empty() {
            head += &format!(", {}", joined(&r.stack));
        }
        if let Some(link) = full(r.link.as_deref()) {
            head += &format!(r"\ \ ({})", tex_escape(short_link(link)));
        }
    } else {
        if !r.title.is_empty() {
            head += &format!(", {}", tex_escape(&r.title));
        }
        if let Some(place) = full(r.location.as_deref()) {
            head += &format!(r" \textit{{({})}}", tex_escape(place));
        }
    }
    let dates = span(Some(&r.start), r.end.as_deref())?;
    Ok(format!(
        "\\cventry{{{head}}}{{{dates}}}\n{}\\vspace{{4pt}}",
        items(bullets)
    ))
}

fn education(kb: &Kb) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for e in &kb.profile.education {
        let s = match e {
            Education::Line(line) => {
                out.push(tex_escape(line) + r"\par");
                continue;
            }
            Education::School(s) => s,
        };
        let dates = span(s.start.as_deref(), s.end.as_deref())?;
        out.push(format!(
            r"\cventry{{\textbf{{{}}}}}{{{dates}}}",
            tex_escape(&s.institution)
        ));
        let place = s.location.as_deref().unwrap_or("");
        if !s.degree.is_empty() || !place.is_empty() {
            let (degree, place) = (tex_escape(&s.degree), tex_escape(place));
            out.push(format!(r"\cventry{{\textit{{{degree}}}}}{{\textit{{{place}}}}}"));
        }
        if !s.notes.is_empty() {
            out.push(items(&s.notes));
        }
        out.push(r"\vspace{3pt}".into());
    }
    Ok(out)
}

fn skills(kb: &Kb, order: &[String]) -> Vec<String> {
    let p = &kb.profile;
    let place: HashMap<String, usize> = order
        .iter()
        .enumerate()
        .map(|(i, s)| (s.to_lowercase(), i))
        .collect();
    let mut out = Vec::new();
    for (group, names) in &p.skills.0 {
        let mut names: Vec<&String> = names.iter().collect();
        names.sort_by_key(|s| place.get(&s.to_lowercase()).copied().unwrap_or(999));
        let title = tex_escape(&group_name(group));
        out.push(format!(r"\textbf{{{title}:}} {}\par", joined(&names)));
    }
    let listed = p.skills.0.iter().any(|(g, _)| g.to_lowercase() == "languages");
    if !p.languages.is_empty() && !listed {
        out.push(format!(r"\textbf{{Languages:}} {}\par", joined(&p.languages)));
    }
    out
}

/// `string.Template.safe_substitute`: `$name`, `${name}` and `$$`; anything else stays as it is.
fn substitute(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() * 2);
    let mut rest = template;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let after = &rest[1..];
        let (name, len) = match after.strip_prefix('{') {
            Some(inner) => (identifier(inner), identifier(inner).len() + 3),
            None => (identifier(after), identifier(after).len() + 1),
        };
        let braced_open = after.starts_with('{') && rest.as_bytes().get(len - 1) != Some(&b'}');
        let value = values.iter().find(|(n, _)| *n == name && !braced_open);
        let used = match value {
            _ if after.starts_with('$') => {
                out.push('$');
                2
            }
            Some((_, v)) => {
                out.push_str(v);
                len
            }
            None => {
                out.push('$');
                1
            }
        };
        rest = &rest[used..];
    }
    out + rest
}

fn identifier(s: &str) -> &str {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let end = s.find(|c| !word(c)).unwrap_or(s.len());
    if s.starts_with(|c: char| c.is_ascii_digit()) {
        ""
    } else {
        &s[..end]
    }
}

pub fn tectonic_available() -> bool {
    tectonic().is_some()
}

fn tectonic() -> Option<PathBuf> {
    let name = format!("tectonic{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(&name))
        .find(|p| p.is_file())
}

/// Page count: tectonic's log ("Output written on x.xdv (1 page"), else the PDF's page tree.
pub fn pdf_pages(pdf: &Path) -> Result<usize> {
    let failed = |e: std::io::Error| Error::Invalid(format!("{}: {e}", pdf.display()));
    if let Ok(log) = std::fs::read(pdf.with_extension("log")) {
        let log = String::from_utf8_lossy(&log);
        if let Some(n) = LOG_PAGES.first_groups(&log).next().and_then(|n| n.parse().ok()) {
            return Ok(n);
        }
    }
    // As text for the patterns; bytes that are not plain ASCII are neither words nor spaces in a bytes pattern.
    let text: String = std::fs::read(pdf)
        .map_err(failed)?
        .into_iter()
        .map(|b| {
            if matches!(b, 0x1c..=0x1f | 0x80..) {
                '\u{1}'
            } else {
                char::from(b)
            }
        })
        .collect();
    let counts = TREE_PAGES.first_groups(&text).filter_map(|n| n.parse().ok());
    Ok(counts.max().unwrap_or_else(|| ONE_PAGE.find_iter(&text).count()))
}

/// The PDF, or None when tectonic is not installed (the .tex is still delivered). The first run may fetch TeX packages.
pub fn compile_pdf(tex_path: &Path, timeout: Duration) -> Result<Option<PathBuf>> {
    let Some(program) = tectonic() else {
        return Ok(None);
    };
    let failed = |what: String| Error::Invalid(format!("tectonic {what}: {}", tex_path.display()));
    // its output is not read: the caller learns success from the exit code, the page count from the log file
    let mut child = Command::new(program)
        .args(["--keep-logs", "--outdir"])
        .arg(tex_path.parent().unwrap_or(Path::new(".")))
        .arg(tex_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| failed(format!("did not start: {e}")))?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait().map_err(|e| failed(e.to_string()))? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(failed(format!("took longer than {} s", timeout.as_secs())));
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    if !status.success() {
        return Err(failed(format!("failed, {status}")));
    }
    let pdf = tex_path.with_extension("pdf");
    Ok(pdf.exists().then_some(pdf))
}

/// Writes `<name>.tex`, and `.pdf` when possible; trailing bullets are dropped until the PDF is one page.
pub fn render_one_page(
    kb: &Kb,
    content: &CvContent,
    out_dir: &Path,
    name: &str,
) -> Result<(PathBuf, Option<PathBuf>)> {
    fit(kb, content, out_dir, name, |tex| {
        let pdf = compile_pdf(tex, COMPILE_TIMEOUT)?;
        pdf.map(|p| Ok((pdf_pages(&p)?, p))).transpose()
    })
}

fn fit(
    kb: &Kb,
    content: &CvContent,
    out_dir: &Path,
    name: &str,
    mut compile: impl FnMut(&Path) -> Result<Option<(usize, PathBuf)>>,
) -> Result<(PathBuf, Option<PathBuf>)> {
    let path = out_dir.join(format!("{name}.tex"));
    let failed = |e: std::io::Error| Error::Invalid(format!("{}: {e}", path.display()));
    std::fs::create_dir_all(out_dir).map_err(failed)?;
    let mut content = content.clone();
    loop {
        std::fs::write(&path, build_tex(kb, &content)?).map_err(failed)?;
        match compile(&path)? {
            Some((pages, _)) if pages > 1 && content.bullets.len() > 3 => content.bullets.pop(),
            made => return Ok((path, made.map(|(_, pdf)| pdf))),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kb::example;

    fn all_bullets(kb: &Kb) -> CvContent {
        CvContent {
            bullets: kb
                .facts
                .iter()
                .map(|f| (f.id.clone(), f.statement.clone()))
                .collect(),
            ..CvContent::default()
        }
    }

    fn temp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("jobpipe-render-{name}-{}", std::process::id()))
    }

    #[test]
    fn small_parts() {
        assert_eq!(tex_escape("50% & C# {x}_$"), r"50\% \& C\# \{x\}\_\$");
        assert_eq!(group_name("testing_and_ci"), "Testing and CI");
        assert_eq!(group_name("ml and data"), "ML and data");
        assert_eq!(phone("+70001112233"), "+7 000 111 22 33");
        assert_eq!(phone("+44 20 1234"), "+44 20 1234");
        assert_eq!(
            tex("2x better, 4.5x faster"),
            r"2$\times$ better, 4.5$\times$ faster"
        );
        assert_eq!(month(Some("2023-04")).unwrap(), "April 2023");
        assert!(month(Some("2023-13")).is_err() && month(Some("soon!")).is_err());
    }

    #[test]
    fn placeholders_like_pythons_template() {
        let v = [("name", "A $name"), ("x_1", "B")];
        assert_eq!(
            substitute("$name ${name} $$name $names ${x_1}$ ${name $1 ${} $", &v),
            "A $name A $name $name $names B$ ${name $1 ${} $"
        );
    }

    #[test]
    fn the_least_relevant_bullets_go_until_one_page_is_left() {
        let (kb, dir) = (example(), temp("fit"));
        let mut pages = vec![1, 2, 3];
        let content = all_bullets(&kb);
        let one = |tex: &Path| Ok(Some((pages.pop().unwrap(), tex.to_owned())));
        let (tex, pdf) = fit(&kb, &content, &dir, "cv", one).unwrap();
        let text = std::fs::read_to_string(tex).unwrap();
        assert_eq!(
            text.matches(r"\item").count() + text.matches("ICPC").count(),
            content.bullets.len() - 2
        );
        assert!(pdf.is_some() && !text.replace(r"\$", "").contains('$'));

        let mut tries = 0;
        let never = |tex: &Path| {
            tries += 1;
            Ok(Some((2, tex.to_owned())))
        };
        fit(&kb, &content, &dir, "cv", never).unwrap();
        assert_eq!(
            tries,
            content.bullets.len() - 2,
            "three bullets stay whatever the page count"
        );
        let (_, none) = fit(&kb, &content, &dir, "cv", |_| Ok(None)).unwrap();
        assert!(none.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pages_are_counted_from_the_log_or_the_page_tree() {
        let dir = temp("pages");
        std::fs::create_dir_all(&dir).unwrap();
        let pdf = dir.join("x.pdf");
        std::fs::write(
            &pdf,
            b"%PDF-1.5\n\xe2\n<< /Type /Pages /Kids [2 0 R 3 0 R] /Count 2 >> endobj",
        )
        .unwrap();
        assert_eq!(pdf_pages(&pdf).unwrap(), 2);
        std::fs::write(
            &pdf,
            b"<< /Type /Page >> << /Type/Page/Parent 1 0 R >> /Type /PageX",
        )
        .unwrap();
        assert_eq!(pdf_pages(&pdf).unwrap(), 2);
        std::fs::write(dir.join("x.log"), "Output written on x.xdv (3 pages, 99 bytes).").unwrap();
        assert_eq!(pdf_pages(&pdf).unwrap(), 3);
        let _ = std::fs::remove_dir_all(dir);
    }
}
