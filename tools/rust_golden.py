"""Golden answers of the Python functions that are ported to Rust (ADR 0049).

    uv run python tools/rust_golden.py            # rewrite tests/fixtures/rust_golden.json
    uv run python tools/rust_golden.py --cases 20000 --out /tmp/big.json    # a larger run, not for the repo

`tests/test_rust_golden.py` fails when the Python code no longer gives these answers; the Rust tests
(`rust/crates/jobpipe-collect/tests/golden.rs`) fail when the Rust code does not. So a change of a filter or a signal
in Python cannot leave the Rust version behind unnoticed: regenerate the file, then make the Rust tests pass.

All texts are made up here; nothing is copied from real postings.
"""
from __future__ import annotations

import argparse
import html
import json
import random
import sys
from pathlib import Path

import yaml

from jobpipe.adapters.sources.base import iso_utc
from jobpipe.adapters.sources.community import parse_tg_page
from jobpipe.config.settings import FiltersCfg, PolicyCfg
from jobpipe.domain import states
from jobpipe.domain.job import Posting
from jobpipe.services import deeplink, geo
from jobpipe.services import text as T
from jobpipe.services.hn_apply import apply_target
from jobpipe.services.prefilter import decide

REPO = Path(__file__).resolve().parents[1]
OUT = REPO / "tests" / "fixtures" / "rust_golden.json"
SEED = 20261223

HTML_BITS = [
    "<p>", "</p>", "<br>", "<br/>", "<br />", "<ul><li>", "</li>", "<li/>", "</ul>", "<div class='a b'>", "</div >",
    '<a href="https://x/?a=1&amp;b=2">', "<a href='x>y'>", "<a href= \"open>", "<a b = c/>", '<a "x">', "</a>", "<",
    "</", "</>", "</ p>", "<!-- c -- > -->", "<!-->", "<!--->", "<!-- open", "--!>", "<!doctype html>", "<![CDATA[x]]>",
    "<![if !x]>", "<!x>", "<?pi?>", "<script>", "</script>", "<style>p{}</style >", "<title>a &amp; <b></title>",
    "<textarea>", "</textarea>", "<svg/>", "<h1>", "</H1>", "<TR>", "<section>", "<p", "<1", "a < b", "x>y", "\n",
    "\r\n",
    "\u00a0", "\u2028", "\x1f", " ", "  ", "\t", "&nbsp;", "&amp;", "&amp", "&ampx", "&lt;b&gt;", "&notit;", "&#8226;",
    "&#x27;", "&#X41", "&#0;", "&#128;", "&#xD800;", "&#99999999999;", "&#1;", "&#;", "&;", "& ", "&unknown;", "&copy",
    "&NotEqualTilde;", "C++", "Senior", "Разработчик", "\u0438\u0306", "emoji 🛡", "'", '"', "/", "=",
]
TEXT_BITS = [
    "We offer visa sponsorship", "Visa sponsorship is not available", "without sponsorship for an export license",
    "you must have the right to work in the UK", "right to work in the united kingdom is required", "H1B support",
    "We can sponsor", "no visa", "Визовая поддержка не предоставляется", "поможем с визой", "оформляем визу",
    "relocation package", "релокация", "remote", "Remote-first", "on-site only", "no remote", "в офисе", "удалённо",
    "удаленка", "work from anywhere", "5+ years of C++ experience", "at least three years", "minimum of five years",
    "3-5 years' experience", "over 10 years in the market", "more than 7 years of professional experience",
    "experience: 6 years", "4+ yrs with Kafka", "25+ years of experience", "опыт от 3 лет", "от 5-ти лет опыта",
    "не менее 4 лет, опыт", "6+ лет опыта", "nice to have", "a big plus", "будет плюсом", "€90k - €120k", "$150,000",
    "$17.5M", "120 000 ₸", "900 000 - 1 200 000 руб.", "USD 100k to 130k", "£45.000", "salary", "вилка", "C++", "Rust",
    "low-latency", "Go", "Java", "Kubernetes", "senior", "мидл", "timezone", "security clearance", "US persons only",
    "ITAR", "must be a US citizen", "EU citizenship required", "гражданство РФ", "the team", "trading", "и", "для",
    "\u0432\u0438\u0437\u0430\u0306", "İnternship", "ıos", "a_b", "x\u203fy", "٣+ years of experience", "½", "Ⅷ",
]
JOINS = [" ", " ", " ", ", ", ". ", ".\n", "\n", "\n\n", "; ", "! ", "? ", " \n ", ".", "\u00a0", " - "]
TITLES = [
    "C++ Software Engineer", "Senior Backend Developer", "Software Engineering Intern", "Staff Software Engineer",
    "Member of Technical Staff, Software", "Account Executive", "Разработчик C++", "Стажёр-разработчик", "Инженер",
    "iOS Developer", "Quant Developer", "Developer (C#/.NET)", "DevOps", "Dev  Lead", "Лид разработчик", "SWE II", "",
    "Engineering Manager, Trading Systems", "\u0130nternship engineer", "Low Latency C++ Developer",
    "Back-End Engineer",
]
COMPANIES = [
    "Acme Inc.", "Acme B.V.", "Beta Technologies Co., Ltd", "Gamma GmbH", "Disco", "Co", "Ёлка",
    "ＦＵＬＬ Ｗｉｄｔｈ", "a+co",
    "Trade™ LLC", "", "O'Neil & Sons", "Straße AG", "Ϊ́ S.A.", "Quant Labs",
]
LOCATIONS = [
    None, "", "Amsterdam, Netherlands", "Berlin", "Remote - EMEA", "New York (HQ)", "Moscow, Russia", "Минск, Беларусь",
    "London / Dublin", "Almaty, Kazakhstan", "Sydney,  Australia", "San Francisco, USA", "Dubai, UAE", "RU",
    "Zürich; Genf",
    "Paris | Lyon", "Санкт-Петербург", "Czech Republic", "Istanbul, Türkiye", "Anywhere",
]
DATES = [
    "2026-11-25T10:09:55-05:00", "2026-11-25T10:09:55Z", "2026-11-25T23:59:59.999+06:00", "2026-11-25",
    "2026-11-25T10:09:55", "", "soon", None, "2026-13-01T00:00:00Z", " 2026-11-25 10:09 ", "2026-11-25T10:09:55+0600",
    "Wed, 25 Nov 2026 10:09:55 +0000", "Wed, 25 Nov 2026 10:09:55 GMT", "25 Nov 2026 10:09:55 -0500",
    "Mon, 25 Nov 2026 10:09:55 +0000", "November 5, 2026", "November 31, 2026", "2026-11-25 10:09:55.123456",
    1795600000, 1795600000999, 1795600000.5, 0,
]
HN_BITS = [
    "Acme | C++ Engineer | Berlin | ONSITE", "<p>", "<p>", "<p>", "<pre>", "To apply, ", "Apply here: ", "email ",
    "Send your CV to ",
    "Questions? ", "please mention HN", "include a cover letter", "with the subject line HN", "tell us why", "resume",
    "jobs@example.com", "Jobs@Example.com.", "cv [at] example [dot] com", "cv (at) example.com", "press@example.com",
    '<a href="https:&#x2F;&#x2F;jobs.lever.co&#x2F;acme&#x2F;1">https:&#x2F;&#x2F;jobs.lever.co</a>',
    '<a href="https:&#x2F;&#x2F;acme.example&#x2F;careers" rel="nofollow">careers</a>',
    '<a href="http://boards.greenhouse.io/acme">jobs</a>', '<a href="https://github.com/acme">code</a>',
    '<a href="https://evil.example/greenhouse.io/x">x</a>', "We build trading systems.", "é", "K",
]
LINK_TEXT = [
    "Senior C++&nbsp;Engineer", "Straße", "ΣΊΣΥΦΟΣ ς", "İstanbul", "ıos", "ﬁnance", "ŉ", "ẞ",
    "&amp;lt;p&amp;gt;low latency",
    "&lt;b&gt;trading&lt;/b&gt;", "<li>distributed systems", "C#/.NET", "разработчик", "a_b", "x1y2", "word",
    "ＦＵＬＬ",
    "\u0438\u0306", "naïve", "co-op",
]
SLUG_NAMES = [
    ("Open CX", "https://himalayas.app/companies/open-cx/jobs/x"), ("EnCharge AI", "https://jobicy.com/jobs/1-x"),
    ("Аrctic7", ""), ("A", ""), ("Acme &amp; Sons, Inc.", "https://himalayas.app/companies/acme_1/"), ("+x", ""),
    ("", ""),
    ("Ünï Code", "https://himalayas.app/companies/Ünï/jobs"), ("Big Co.", "https://x/companies/BigCo/jobs"),
]
POST_BITS = [
    '<div class="tgme_widget_message js-w" data-post="ch/5">', '<div class="tgme_widget_message" data-post="ch/6">',
    '<div class="tgme_widget_message_text js-message_text">', '<div class="tgme_widget_message_text">',
    "</div>", "</div>",
    "<div>", '<time datetime="2026-11-20T10:00:00+00:00" class="time">', "<time>", "<br/>", "<br>", "<b>", "</b>",
    '<div data-post="ch/7">', "<DIV CLASS='tgme_widget_message' DATA-POST=ch/8>", '<time datetime="">',
]


def _mix(rng: random.Random, bits: list[str], joins: list[str], most: int) -> str:
    out = []
    for _ in range(rng.randint(1, most)):
        out += [rng.choice(bits), rng.choice(joins)]
    return "".join(out)


def build(cases: int = 250) -> dict:
    rng = random.Random(SEED)
    filters = FiltersCfg.model_validate(
        yaml.safe_load((REPO / "config.example" / "filters.yaml").read_text(encoding="utf-8")))
    authorized = PolicyCfg().work_authorized_countries

    pages = [*HTML_BITS, *(_mix(rng, HTML_BITS, ["", "", " ", "text "], 14) for _ in range(cases))]
    texts = [*TEXT_BITS, "", *(_mix(rng, TEXT_BITS, JOINS, 24) for _ in range(cases))]
    texts += ["word " * 2000 + "remote", "я" * 9000]
    more = random.Random(SEED + 1)          # apart, so that a new group leaves the cases above as they were
    comments = [_mix(more, HN_BITS, ["", " ", "\n"], 12) for _ in range(cases)]
    listings = [*LINK_TEXT, *(_mix(more, LINK_TEXT + HTML_BITS, JOINS, 10) for _ in range(cases))]
    previews = [_mix(more, POST_BITS * 3 + HTML_BITS, ["", " text ", "\n"], 24) for _ in range(cases)]
    jobs = []
    for _ in range(cases):
        loc = rng.choice(LOCATIONS)
        p = Posting(source="t", kind="ats", source_job_id="1", company=rng.choice(COMPANIES), title=rng.choice(TITLES),
                    url="https://x", description=_mix(rng, TEXT_BITS, JOINS, 8), location=loc,
                    country=geo.country_from_location(loc), remote=rng.choice([None, None, "Remote", "Hybrid"]))
        d = decide(p, filters, authorized)
        jobs.append({"company": p.company, "title": p.title, "description": p.description, "location": loc,
                     "country": p.country, "remote": p.remote, "rule": d.rule, "matched": d.matched,
                     "signals": d.signals, "fingerprint": T.fingerprint(p.company, p.title, loc)})
    return {
        "html": [[s, T.html_to_text(s), T.html_to_text(html.escape(s), unescape_first=True)] for s in pages],
        "unescape": [[s, html.unescape(s)] for s in pages],
        "text": [{"text": s, "visa": T.visa_signal(s), "remote": T.remote_signal(s), "salary": T.salary_text(s),
                  "lang": T.detect_lang(s), "years": T.required_years(s), "excerpt": T.excerpt(s),
                  "clip": T.clip(s, 40)} for s in texts],
        "jobs": jobs,
        "company": [[c, T.norm_company(c)] for c in COMPANIES],
        "country": [[v, geo.country_from_location(v)] for v in LOCATIONS],
        "dates": [[d, iso_utc(d)] for d in DATES],
        "hn_apply": [[c, apply_target(c)] for c in comments],
        "words": [[s, deeplink._norm(s), sorted(deeplink._words(s))] for s in listings],
        "slugs": [[c, u, deeplink.board_slugs(c, u)] for c, u in SLUG_NAMES],
        "telegram": [[s, parse_tg_page(s)] for s in previews],
        "states": {name: {"initial": initial, "edges": {s: sorted(t) for s, t in table.items()}}
                   for name, (table, initial) in states.MACHINES.items()},
    }


def dump(data: dict) -> str:
    """One case per line, so a diff shows which answers changed."""
    parts = []
    for key, value in data.items():
        rows = value if isinstance(value, list) else [value]
        body = ",\n".join(json.dumps(r, ensure_ascii=True, sort_keys=True) for r in rows)
        parts.append(f"{json.dumps(key)}: [\n{body}\n]")
    return "{\n" + ",\n".join(parts) + "\n}\n"


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    ap.add_argument("--cases", type=int, default=250)
    ap.add_argument("--out", type=Path, default=OUT)
    args = ap.parse_args(argv)
    args.out.write_text(dump(build(args.cases)), encoding="utf-8", newline="\n")
    print(f"wrote {args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
