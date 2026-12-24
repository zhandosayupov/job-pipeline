"""CV rendering: LaTeX from the template and the chosen facts; PDF with tectonic when installed.

Content comes only from the knowledge base and the tailoring plan (ADR 0008). The page limit is
enforced by dropping the least relevant bullets until the PDF has one page.
"""
from __future__ import annotations

import re
import shutil
import subprocess
from dataclasses import dataclass
from pathlib import Path
from string import Template

from ..config.settings import REPO_ROOT
from .kb import KnowledgeBase

_TEX_SPECIALS = {"\\": r"\textbackslash{}", "&": r"\&", "%": r"\%", "$": r"\$", "#": r"\#", "_": r"\_",
                 "{": r"\{", "}": r"\}", "~": r"\textasciitilde{}", "^": r"\textasciicircum{}"}


def tex_escape(s: str) -> str:
    return "".join(_TEX_SPECIALS.get(ch, ch) for ch in s)


@dataclass
class CvContent:
    summary: str
    bullets: list[tuple[str, str]]          # (fact_id, wording)
    skills_order: list[str]


_MONTHS = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October",
           "November", "December"]
_BOLD = re.compile(r"\*\*(.+?)\*\*")
_TIMES = re.compile(r"(\d)x(?=[\s.,;:)]|$)")          # "2x", "4.5x" -> 2×, 4.5×
_ACRONYMS = {"ci", "ml", "ai", "api", "sql", "ui", "qa", "os", "hft", "cd"}


def _month(ym: str | None) -> str:
    """YYYY-MM -> "April 2023", YYYY -> "2023", None -> "present"."""
    if not ym:
        return "present"
    if len(ym) == 4:
        return ym
    y, m = ym[:7].split("-")
    return f"{_MONTHS[int(m) - 1]} {y}"


def _span(start: str | None, end: str | None) -> str:
    return f"{_month(start)} - {_month(end)}" if start else ""


def _tex(s: str) -> str:
    """Escape, then turn **bold** (allowed in fact wordings) into \textbf."""
    out = _BOLD.sub(lambda m: r"\textbf{" + m.group(1) + "}", tex_escape(s))
    return _TIMES.sub(r"\1$\\times$", out)


def _items(lines: list[str]) -> str:
    return "\\begin{itemize}\n" + "\n".join(rf"\item {_tex(b)}" for b in lines) + "\n\\end{itemize}"


def _short_link(url: str) -> str:
    return re.sub(r"^https?://(www\.)?", "", url).rstrip("/")


def _group_name(g: str) -> str:
    words = [w.upper() if w.lower() in _ACRONYMS else w for w in g.replace("_", " ").split()]
    out = " ".join(words)
    return out[:1].upper() + out[1:]


def _phone(p: str) -> str:
    """+7XXXXXXXXXX -> +7 XXX XXX XX XX (Kazakhstan/Russia); other numbers as written."""
    d = re.sub(r"[^\d+]", "", p)
    if re.fullmatch(r"\+7\d{10}", d):
        return f"{d[:2]} {d[2:5]} {d[5:8]} {d[8:10]} {d[10:]}"
    return p


def build_tex(kb: KnowledgeBase, content: CvContent, template: Path | None = None) -> str:
    tpl = Template((template or REPO_ROOT / "templates" / "cv.tex").read_text(encoding="utf-8"))
    p = kb.profile
    line1 = [x for x in (p.location, _phone(p.phone) if p.phone else None, p.email) if x]
    line2 = [_short_link(u) for u in p.links.values()]
    if p.relocation:
        line2.append(f"Open to relocation: {p.relocation}")
    contact = "\n".join(r"\sep ".join(tex_escape(c) for c in ln) + r"\par" for ln in (line1, line2) if ln)

    by_role: dict[str | None, list[str]] = {}
    general: dict[str, list[tuple[str, str]]] = {}
    for fid, wording in content.bullets:
        f = kb.fact(fid)
        if f is not None and f.role is None:
            general.setdefault(f.kind, []).append((fid, wording))
        else:
            by_role.setdefault(f.role if f else None, []).append(wording)

    def role_block(r) -> str:
        items = by_role.get(r.id, [])
        if r.kind == "project":
            head = rf"\textbf{{{tex_escape(r.employer)}}}"
            if r.stack:
                head += ", " + tex_escape(", ".join(r.stack))
            if r.link:
                head += rf"\ \ ({tex_escape(_short_link(r.link))})"
        else:
            head = rf"\textbf{{{tex_escape(r.employer)}}}" + (f", {tex_escape(r.title)}" if r.title else "")
            if r.location:
                head += rf" \textit{{({tex_escape(r.location)})}}"
        return rf"\cventry{{{head}}}{{{_span(r.start, r.end)}}}" + "\n" + _items(items) + r"\vspace{4pt}"

    newest_first = sorted(kb.roles, key=lambda r: (r.end or "9999", r.start), reverse=True)
    jobs = [role_block(r) for r in newest_first if r.kind == "job" and by_role.get(r.id)]
    projects = [role_block(r) for r in newest_first if r.kind == "project" and by_role.get(r.id)]
    loose = [w for _, w in general.get("project", [])]
    if loose:
        projects.append(_items(loose))

    awards = []
    for fid, w in general.get("award", []):
        f = kb.fact(fid)
        awards.append(rf"\cventry{{{_tex(w)}}}{{{tex_escape(f.date or '')}}}")

    edu = []
    for e in p.education:
        if isinstance(e, str):
            edu.append(tex_escape(e) + r"\par")
            continue
        edu.append(rf"\cventry{{\textbf{{{tex_escape(e.institution)}}}}}{{{_span(e.start, e.end)}}}")
        if e.degree or e.location:
            edu.append(rf"\cventry{{\textit{{{tex_escape(e.degree)}}}}}{{\textit{{{tex_escape(e.location or '')}}}}}")
        if e.notes:
            edu.append(_items(e.notes))
        edu.append(r"\vspace{3pt}")
    if not any(not isinstance(e, str) for e in p.education):   # old-style KB: education facts as lines
        edu += [_tex(w) + r"\par" for _, w in general.get("education", [])]

    order = {s.lower(): i for i, s in enumerate(content.skills_order)}
    skills = []
    for group, items in p.skills.items():
        items = sorted(items, key=lambda s: order.get(s.lower(), 999))
        skills.append(rf"\textbf{{{tex_escape(_group_name(group))}:}} " + ", ".join(tex_escape(s) for s in items)
                      + r"\par")
    if p.languages and not any(g.lower() == "languages" for g in p.skills):
        skills.append(r"\textbf{Languages:} " + ", ".join(tex_escape(x) for x in p.languages) + r"\par")

    sections = []
    for title, body in (("Experience", jobs), ("Projects", projects), ("Achievements", awards),
                        ("Education", edu), ("Skills", skills)):
        if body:
            sections.append(rf"\cvsection{{{title}}}" + "\n" + "\n".join(body))
    summary = (tex_escape(content.summary) + r"\par") if content.summary and content.summary != p.headline else ""
    return tpl.safe_substitute(
        name=tex_escape(p.name), headline=(tex_escape(p.headline) + r"\par") if p.headline else "",
        contact=contact, summary=summary, sections="\n".join(sections),
    )


def tectonic_available() -> bool:
    return shutil.which("tectonic") is not None


def pdf_pages(pdf: Path) -> int:
    """Page count: tectonic's log ("Output written on x.xdv (1 page"), else the PDF page tree."""
    log = pdf.with_suffix(".log")
    if log.exists():
        m = re.search(r"Output written on .*?\((\d+) pages?", log.read_text(encoding="utf-8", errors="replace"))
        if m:
            return int(m.group(1))
    data = pdf.read_bytes()
    counts = [int(x) for x in re.findall(rb"/Type\s*/Pages\b[^>]*?/Count\s+(\d+)", data)]
    return max(counts) if counts else len(re.findall(rb"/Type\s*/Page\b", data))


def compile_pdf(tex_path: Path, timeout_s: int = 180) -> Path | None:
    """Compile with tectonic if installed; None when it is not (the .tex is still delivered)."""
    if not tectonic_available():
        return None
    subprocess.run(["tectonic", "--keep-logs", "--outdir", str(tex_path.parent), str(tex_path)],
                   check=True, timeout=timeout_s, capture_output=True)
    pdf = tex_path.with_suffix(".pdf")
    return pdf if pdf.exists() else None


def render_one_page(kb: KnowledgeBase, content: CvContent, out_dir: Path, name: str = "cv") -> tuple[Path, Path | None]:
    """Write <name>.tex (and .pdf when possible); drop trailing bullets until the PDF is one page."""
    out_dir.mkdir(parents=True, exist_ok=True)
    bullets = list(content.bullets)
    while True:
        tex = out_dir / f"{name}.tex"
        tex.write_text(build_tex(kb, CvContent(content.summary, bullets, content.skills_order)), encoding="utf-8")
        pdf = compile_pdf(tex)
        if pdf is None or pdf_pages(pdf) <= 1 or len(bullets) <= 3:
            return tex, pdf
        bullets = bullets[:-1]
