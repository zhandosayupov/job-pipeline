"""Golden answers for the CV rendering and `kb extract` (services/render.py, kb_extract.py), see rust_golden.py.

uv run python tools/rust_golden_render.py            # rewrite tests/fixtures/rust_golden_render.json
"""

from __future__ import annotations

import argparse
import json
import random
import sys
import tempfile
from pathlib import Path

import yaml
from rust_golden import dump

from jobpipe.services import kb as kbmod
from jobpipe.services import kb_extract as kx
from jobpipe.services import render
from jobpipe.services.llm_router import _InvalidOutput, _parse

REPO = Path(__file__).resolve().parents[1]
OUT = REPO / "tests" / "fixtures" / "rust_golden_render.json"
SEED = 20261224

BITS = [
    "Cut p99 latency by 35%",
    "**limit order book**",
    "**",
    "***x***",
    "**a\nb**",
    "2x",
    "4.5x faster",
    "10x",
    "x2x.",
    "3x\n",
    "٣x",
    "$name",
    "$$",
    "${sections}",
    "C# & C++",
    "a_b",
    "{x}",
    "}",
    "~",
    "^2",
    "\\",
    "\\textbf{x}",
    "#1",
    "50 %",
    "R&D",
    "Ускорил поиск",
    "Ёж",
    "на 35%",
    "—",
    "«ёлочки»",
    "é",
    "日本",
    "🛡",
    "\u00a0",
    "\t",
    "",
    "O'Neil",
    '"q"',
    "<b>",
    "|",
    "1 000 000",
    "2 billion documents/day",
    "word " * 30,
    "%",
    "--",
    "`",
    "*",
    "x",
]
WORDS = [
    "C++",
    "C++20",
    "Go",
    "go",
    "Rust",
    "SQL",
    "Linux",
    "CI",
    "Kafka",
    "C#",
    "gRPC",
    "Питон",
    "x_y",
    "",
    "ML",
    "R&D",
]
GROUPS = [
    "Languages",
    "languages",
    "testing_and_ci",
    "ml and data",
    "ci",
    "СУБД",
    "системы и ml",
    "a_b__c",
    "",
    " ",
    "hft/low latency",
    "Os",
    "ßtuff",
    "tools",
]
LINKS = [
    "https://github.com/alex-example",
    "http://www.example.com/",
    "https://www.example.com/a_b//",
    "example.com/x#y",
    "https://example.com/~alex?a=1&b=2",
    "HTTPS://Example.com",
    "",
    "ftp://www.example.com",
]
PHONES = [
    None,
    "",
    "+70001112233",
    "+7 (000) 111-22-33",
    "+7000111223",
    "+0 000 000 0000",
    "8 000 111 22 33",
    "+7٣001112233",
    "tel +7 000 111 22 33",
    "+70001112233\n",
]
DATES = ["2023-07", "2023", "2022-02", "2020-01-15", "2019-12", "2024-9", "2021-12", "1999", "", "2026-08"]
BAD_DATES = ["2021-1", "2023-3-07", "2023-11-30"]                # read, but not written the usual way
EMPLOYERS = [
    "SearchCo",
    "Example State University",
    "Acme & Sons, Inc.",
    "ООО «Пример»",
    "OrderBook",
    "a_b#1",
    "O'Neil",
]
KINDS = ["achievement", "responsibility", "skill", "education", "award", "project", "other"]


def _text(rng: random.Random, most: int = 5) -> str:
    return "".join(rng.choice(BITS) + rng.choice([" ", " ", "", ", ", ". "]) for _ in range(rng.randint(1, most)))


def _some(rng: random.Random, words: list[str], most: int) -> list[str]:
    return [rng.choice(words) for _ in range(rng.randint(0, most))]


def _date(rng: random.Random) -> str:
    return rng.choice(BAD_DATES) if rng.random() < 0.01 else rng.choice(DATES)


def _kb(rng: random.Random) -> dict:
    roles = [
        {
            "id": f"r{i}",
            "employer": rng.choice(EMPLOYERS),
            "title": rng.choice(["", "Engineer (C++)", "R&D_1"]),
            "start": _date(rng),
            "end": rng.choice([None, _date(rng)]),
            "kind": rng.choice(["job", "job", "project"]),
            "location": rng.choice([None, "", "Example City", "Алматы"]),
            "stack": _some(rng, WORDS, 4),
            "link": rng.choice([None, *LINKS]),
        }
        for i in range(rng.randint(0, 5))
    ]
    ids = [None, None, *(r["id"] for r in roles)]
    facts = [
        {
            "id": f"f{i}",
            "statement": _text(rng),
            "role": rng.choice(ids),
            "kind": rng.choice(KINDS),
            "date": rng.choice([None, "", "December 2024", "2024_1"]),
        }
        for i in range(rng.randint(0, 14))
    ]
    skills = {rng.choice(GROUPS): _some(rng, WORDS, 8) for _ in range(rng.randint(0, 4))}
    schools = [
        _text(rng, 2)
        if rng.random() < 0.4
        else {
            "institution": rng.choice(EMPLOYERS),
            "degree": rng.choice(["", "BSc CS", "B.Sc. in C&S"]),
            "start": rng.choice([None, _date(rng)]),
            "end": rng.choice([None, _date(rng)]),
            "location": rng.choice([None, "", "Example City"]),
            "notes": [_text(rng, 2) for _ in range(rng.randint(0, 2))],
        }
        for _ in range(rng.randint(0, 3))
    ]
    profile = {
        "name": rng.choice(["Alex Example", "Алекс Пример", "A_B & C"]),
        "headline": rng.choice(["", "C++ / backend engineer", "R&D"]),
        "email": rng.choice([None, "", "a_b@example.com"]),
        "phone": rng.choice(PHONES),
        "location": rng.choice([None, "", "Almaty, Kazakhstan"]),
        "links": {f"l{i}": rng.choice(LINKS) for i in range(rng.randint(0, 3))},
        "languages": _some(rng, ["English (C1)", "Русский", "K&R"], 2),
        "education": schools,
        "relocation": rng.choice([None, "", "London, Dubai & Rīga"]),
        "skills": skills,
    }
    return {"profile": profile, "roles": roles, "facts": facts}


def _render_case(kb: dict, summary: str, bullets: list, order: list[str]) -> list:
    try:
        tex = render.build_tex(kbmod.KnowledgeBase.model_validate(kb), render.CvContent(summary, bullets, order))
    except (ValueError, IndexError):  # a date in another form
        tex = None
    # as text: the order of links and skill groups must survive a parser that sorts keys
    return [json.dumps(kb, ensure_ascii=False), summary, bullets, order, tex]


def _random_render(rng: random.Random) -> list:
    kb = _kb(rng)
    bullets = [[f["id"], rng.choice([f["statement"], _text(rng)])] for f in kb["facts"] if rng.random() < 0.8]
    if rng.random() < 0.2:
        bullets.append(["nobody", "a wording of an unknown fact"])
    rng.shuffle(bullets)
    summary = rng.choice(["", kb["profile"]["headline"], _text(rng, 3)])
    return _render_case(kb, summary, bullets, _some(rng, [*WORDS, "c++", "LINUX", "питон"], 6))


def _example(change: dict | None = None) -> dict:
    raw = kbmod.load(REPO / "config.example" / "kb").model_dump(exclude={"answers"})
    for key, value in (change or {}).items():
        raw[key] = raw[key] | value if isinstance(value, dict) else raw[key] + value
    return raw


def _example_cases() -> list[list]:
    kb = _example()
    every = [[f["id"], f["statement"]] for f in kb["facts"]]
    layout = _example(
        {
            "roles": [
                {
                    "id": "ob",
                    "kind": "project",
                    "employer": "OrderBook",
                    "start": "2026",
                    "stack": ["C++20", "CMake"],
                    "link": "https://github.com/alex-example/ob",
                }
            ],
            "facts": [
                {"id": "ob-1", "role": "ob", "statement": "Built a **limit order book**.", "kind": "project"},
                {"id": "aw", "statement": "Contest Finalist", "kind": "award", "date": "December 2023"},
            ],
            "profile": {
                "relocation": "London, Dubai",
                "education": [
                    {
                        "institution": "Example State University",
                        "degree": "BSc CS",
                        "start": "2020-08",
                        "end": "2025-06",
                        "location": "Example City",
                        "notes": ["Coursework: Algorithms"],
                    }
                ],
            },
        }
    )
    return [
        _render_case(kb, "C++ engineer", every, ["Go", "C++"]),
        _render_case(kb, "", every[:3], []),
        _render_case(kb, kb["profile"]["headline"], [], ["ClickHouse"]),
        _render_case(layout, "", [["ob-1", "Built a **limit order book**."], ["aw", "Contest Finalist"], *every], []),
    ]


CV = """Alex Example, C++ / backend engineer
SearchCo — Software Engineer (C++), 2023-07 – present
- Cut p99 latency of the ranking service by 35% with a new allocator (C++, Linux)
- Built an incremental index updater for 2.5 billion documents, 1,5 TB, C# tools
- Led a team of 10 engineers; "quoted" O'Neil's path C:\\x
ООО «Пример»: ускорил поиск на 40% (Go, Питон)
Example State University, BSc, 2019
"""
LINES = [x for x in CV.splitlines() if x]
VALUES = [
    None,
    5,
    "",
    "x",
    [],
    ["a"],
    ["a", 1],
    {},
    True,
    "null",
    "2023-07",
    "no",
    "Yes",
    "12:30",
    "1_000",
    "2024-01-01",
    " a ",
    "a: b",
    "#x",
    "é\u00a0",
    "tab\there",
    "multi\nline",
    "-",
    "'",
    "C++",
    "\ufeff",
    "🛡",
    "a #b",
    "e5",
    "~",
]
STATEMENTS = [
    "Cut p99 ranking latency by 35%",
    "Cut p99 latency by 50%",
    "Handled 2.5 billion documents",
    "Stored 1,5 TB",
    "Led a team of 10",
    "Led 10 people in 2019",
    "Ускорил поиск на 40%",
    "Wrote services",
    "35 and 99 and 7",
]
TECH = [
    "C++",
    "Linux",
    "Rust",
    "C#",
    "Go",
    "Питон",
    "O'Neil's path",
    "O'Neil",
    '"Q"',
    'Kafka\'s "x"',
    "",
    "a\\b\n",
    "Ж\u00a0",
]


def _answer(rng: random.Random) -> str:
    roles = [
        {"id": f"r{rng.randint(0, 2)}", "employer": rng.choice([*EMPLOYERS, "Ghost", ""]), "start": "2023-07"}
        for _ in range(rng.randint(0, 3))
    ]
    facts = []
    for _ in range(rng.randint(0, 5)):
        line = rng.choice(LINES)
        quote = rng.choice([line, line.strip("- "), line.upper(), line[: rng.randint(0, len(line))], "not there", ""])
        facts.append(
            {"id": f"f{rng.randint(0, 3)}", "statement": rng.choice(STATEMENTS), "quote": quote}
            | ({"role": rng.choice(["r0", "r1", "r9", None, ""])} if rng.random() < 0.6 else {})
            | ({"tech": _some(rng, TECH, 3)} if rng.random() < 0.6 else {})
            | ({"kind": rng.choice(KINDS)} if rng.random() < 0.4 else {})
            | ({"contribution": rng.choice(["me", "team", "led"])} if rng.random() < 0.4 else {})
        )
    for row in roles + facts:
        optional = (
            ["title", "end", "location", "kind", "stack", "link", "id", "employer"]
            if "employer" in row
            else ["phrasings", "tags", "source", "date", "statement", "kind", "contribution", "quote", "tech"]
        )
        for name in optional:
            if rng.random() < 0.01:
                row[name] = rng.choice(VALUES)
        if rng.random() < 0.01:
            row["surprise"] = 1
        if rng.random() < 0.01:
            row.pop(rng.choice(["id", "start", "statement"]), None)
    out = {"roles": roles, "facts": facts} | ({"note": "extra"} if rng.random() < 0.1 else {})
    if rng.random() < 0.05:
        out[rng.choice(["roles", "facts"])] = rng.choice([None, {}, [1], "x"])
    return json.dumps(out, ensure_ascii=rng.random() < 0.5)


def _extract_case(text: str) -> list:
    try:
        res = kx.check(_parse(kx.Extracted, text), CV)
    except _InvalidOutput as e:
        return [text, CV, str(e), None]
    with tempfile.TemporaryDirectory() as tmp:
        written = kx.write_draft(res, Path(tmp)).read_text(encoding="utf-8")
    return [text, CV, res.dropped, yaml.safe_load(written)]


def build(cases: int = 60) -> dict:
    rng = random.Random(SEED)
    quote = "Cut p99 latency of the ranking service by 35% with a new allocator (C++, Linux)"
    known = {
        "roles": [
            {"id": "searchco", "employer": "SearchCo", "title": "Software Engineer (C++)", "start": "2023-07"},
            {"id": "ghost", "employer": "Ghost", "title": "SWE", "start": "2020-01"},
        ],
        "facts": [
            {
                "id": "lat",
                "role": "searchco",
                "statement": "Cut p99 ranking latency by 35%",
                "tech": ["C++"],
                "quote": quote,
            },
            {"id": "lat2", "role": "searchco", "statement": "Cut p99 ranking latency by 50%", "quote": quote},
            {"id": "rust", "statement": "Wrote Rust services", "tech": ["Rust"], "quote": "Built an incremental"},
            {"id": "lat", "role": "ghost", "statement": "Cut latency", "quote": quote},
        ],
    }
    return {
        "render": [*_example_cases(), *(_random_render(rng) for _ in range(cases))],
        "extract": [_extract_case(t) for t in ["{}", "none", json.dumps(known), *(_answer(rng) for _ in range(cases))]],
    }


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    ap.add_argument("--cases", type=int, default=60)
    ap.add_argument("--out", type=Path, default=OUT)
    args = ap.parse_args(argv)
    args.out.write_text(dump(build(args.cases)), encoding="utf-8", newline="\n")
    print(f"wrote {args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
