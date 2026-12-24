"""Golden answers of the form questions (services/questions.py) for the Rust version: the texts, the rows, the prompt
variables and the owner's kb/answers.yaml after each edit.

    uv run python tools/rust_golden_questions.py            # rewrite tests/fixtures/rust_golden_questions.json
    uv run python tools/rust_golden_questions.py --cases 5000 --out /tmp/big.json    # a larger run, not for the repo

`rust/crates/jobpipe-apply/tests/golden_questions.rs` checks them; see tools/rust_golden.py. "error" is where Python
raises. All people, firms and texts are made up.
"""
from __future__ import annotations

import argparse
import json
import random
import shutil
import sys
import tempfile
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

import yaml
from rust_golden import dump
from rust_golden_gates import LABELS, OPTIONS, _calendar, _Day

from jobpipe.adapters.storage.db import open_db
from jobpipe.clock import FakeClock, iso
from jobpipe.config.settings import AppConfig, LLMConfig, Paths, Secrets, Settings
from jobpipe.services import kb as kbmod
from jobpipe.services import questions
from jobpipe.services.llm_router import LLMUnavailable

REPO = Path(__file__).resolve().parents[1]
OUT = REPO / "tests" / "fixtures" / "rust_golden_questions.json"
KB = REPO / "config.example" / "kb"
SEED = 20261226
NOW = datetime(2026, 12, 23, 6, 0, tzinfo=UTC)

FIRMS = ["Acme", "OpenAI", "Snowflake", "Grafana  Labs", "C++ & Co. (EU)", "Ёлка и Ко", "at", "", "a.b"]
ASKED = [
    "Have you ever interviewed at Anthropic  before? *", "Have you ever interviewed at OpenAI before?",
    "Have you worked at Snowflake in the past?", "Why {firm}?", "Tell us about your work with {firm} #1 [optional] ~5%",
    "What address will you work from?", "How soon could you join us after an offer?", "Favourite colour?",
    "Describe a hard problem you solved", "Tell us about a project you are proud of", "Почему {firm}? Расскажите!",
    "Can you work onsite at our Kings Cross office 2 days per week?", "Years of Rust in production",
    "Can you work onsite at our Sunnyvale office 2 days a week?", "SMS consent?", "Pronouns", "Website",
    "Were you referred to this position by a senior leader?", "Expected salary", "a & b - c | d ^ e $ f {{g}} \\ h",
    "How many years of experience do you have as a Solutions Engineer?", "Exercise Submission (Shared URL)",
    "Please complete the take-home assignment", "Which countries could you work in?", "What is your notice period?",
    "Where did you first hear about this role?", "Will you require visa sponsorship in the country you reside in?",
    "How did you perform in mathematics at high school?", "Tell us about your Kubernetes work", "  AI policy? \n ok ",
    "Who is your current or previous employer?", "Are you open to relocation to Berlin?", "Straße, İstanbul: ΟΔΟΣ?",
]
SAVED = [
    (r"^how\s+many\s+years\s+of\s+experience\s+do\s+you\s+have\s+as\s+a\s+software\s+engineer\?$", "3 years"),
    (r"^can you work onsite at our kings cross office 2 days a week\?$", "Yes"),
    (r"^do\s+you\s+now\s+require\s+visa\s+sponsorship\?$", "Yes"),
    (r"^tell\s+us\s+about\s+your\s+work\s+with\s+.+\s+\#1$", "Built an indexer."),
    ("favou?rite colou?r", "Blue"), ("countries could you work", "Germany; Spain"), ("hear about this role",
                                                                                     "LinkedIn"),
    ("projects? you .* proud", "The order book simulator."), ("почему .+", "Мне нравится продукт."),
]
VALUES = [
    "Yes", "no", "No", "ON", "y", "~", "null", "Null", "", " ", "12", "+7", "0", "012", "0b1", "0x1F", "1_000",
    "1.5", "1.",
    ".5", "1e3", "1.5e3", "1.5e+3", "-.5", "+.inf", ".NaN", "0o17", "12:30", "1:2:3.4", "2026-12-01",
    "2026-12-01 10:00",
    "2026-1-1T1:00:00Z", "2026-12-01 10:00:00 +05:00", "=", "<<", "it's", "'quoted'", '"double"', 'a "b" c',
    "a: b", "a:b",
    "ends:", ":start", "a #b", "a#b", "#tag", "- item", "-item", "-", "--- x", "...", "? x", "?x", "@you",
    "`x`", "%x", "%",
    "*star", "&amp", "!x", "|", "> x", "[a]", "{a: 1}", "a, b", "a]b", "back\\slash", "tab\there", "one\ntwo",
    "one\n\ntwo\n\n\nthree", "one \ntwo", "one\n two", "  led\nby", "trail\n", "Да, готов к переезду.", "Нет", "ё: й",
    "«кавычки» — тире…", "emoji 🙂 here", "🙂\tтаб", "nbsp\u00a0x", "zero\u200bwidth", "bom\ufeff", "nel\u0085x",
    "ls\u2028x", "bell\x07", "esc\x1b[0m", "c1\x9b", "\U0010fffd", "a\r\nb", "note: null", "# asked as: x",
                                      "Germany; Spain",
    "https://example.com/a?b=c#d", "+0 000 000 0000", "alex@example.com", "C++", "C#", "100%", "$5,000",
    "a\\nb", "true ",
]
FILES = [
    None, "", "answers:\n", "answers: []\n", "# mine\n",
    "# top\nanswers:\n  # why\n  - topic: a\n    answer: b # c\n\n\n",
    "# top\r\nanswers:\r\n  - topic: a\r\n    answer: b\r\n", "answers:\n- topic: a\n  answer: b\n", "other: 1\n",
    "\nanswers:\n  - {topic: a, answer: 'b'}", "answers: [", "answers:\n  - topic: a\n    answer: b\n    bad: 1\n",
    "answers:\n  - topic: a\n    answer: |\n      x\n  - y\n",
]
WORDS = ["indexer", "it's", "C++:", "#1", "да", "\"x\"", "🙂", "2026-12-01", "a", "of", "\\", "-", "latency"]


class _Router:
    """Answers every call with one object, or not at all; keeps the variables."""

    def __init__(self, reply: dict | None):
        self.reply, self.seen = reply, []

    def complete(self, task: str, variables: dict, schema: Any = None, personal: bool = False) -> Any:
        assert personal
        self.seen.append([task, dict(variables)])
        if self.reply is None:
            raise LLMUnavailable(task, ["gemini: skipped (no key GEMINI_API_KEY)"])
        return type("C", (), {"data": schema.model_validate(self.reply)})()


def _cfg(home: Path) -> AppConfig:
    paths = Paths(home=home, config_dir=home / "config", data_dir=home, db_path=home / "t.db",
                  prompts_dir=REPO / "prompts", secrets_file=home / "none")
    return AppConfig(paths=paths, settings=Settings(), llm=LLMConfig(), secrets=Secrets({}))


def _home(tmp: str, answers: str | None = None) -> Path:
    home = Path(tmp)
    shutil.copytree(KB, home / "kb")
    file = home / "kb" / "answers.yaml"
    if answers is None:
        file.unlink()
    else:
        file.write_bytes(answers.encode())
    return home


def _text(home: Path) -> str | None:
    file = home / "kb" / "answers.yaml"
    return file.read_bytes().decode() if file.exists() else None


def _saved(before: str | None, items: list[list[str]], drop: str) -> list:
    """The file after each item was appended, then with one of them removed, and what it holds at the end."""
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        home, texts = _home(tmp, before), []
        cfg = _cfg(home)
        for pattern, label, value in items:
            try:
                questions.save_answer(cfg, pattern, label, value)
                texts.append(_text(home))
            except Exception:
                texts.append(["error", _text(home)])
        try:
            held: Any = [[a.question_patterns, a.answer] for a in kbmod.load(home / "kb").answers]
        except Exception:
            held = "error"
        try:
            removed: Any = questions._remove_answer(cfg, drop)
        except Exception:
            removed = "error"
        return [before, items, drop, {"texts": texts, "held": held, "removed": removed, "left": _text(home)}]


def _long(rng: random.Random) -> str:
    text = [rng.choice(WORDS) + rng.choice([" ", " ", " ", " ", "  ", "\n" if rng.random() < 0.1 else " "])
            for _ in range(rng.randrange(200, 500))]
    return "".join(text).strip()


def _files(rng: random.Random, cases: int) -> list[list]:
    pat = lambda: questions.pattern_for(rng.choice(ASKED).format(firm="Acme"), rng.choice(FIRMS))  # noqa: E731
    out = []
    values = [VALUES[i:i + 3] for i in range(0, len(VALUES), 3)]
    for i in range(max(cases // 6, len(values))):
        chosen = values[i] if i < len(values) else [
            rng.choice([rng.choice(VALUES), "".join(rng.choices(["a", " ", "'", '"', ":", "#", "\n", "-", "1",
                                                                 "ж", "\\", ",",
                                                                 "\t", "e", ".", "🙂"], k=rng.randrange(1, 9)))])
            for _ in range(3)]
        items = [[pat(), rng.choice(ASKED), v] for v in chosen]
        out.append(_saved(rng.choice(FILES[1:7]), items, rng.choice(items)[0]))
    example = (KB / "answers.yaml").read_text(encoding="utf-8")
    out += [_saved(f, [["^x$", "x" * 200, "It is: fine"]], "^x$") for f in [*FILES, example]]
    out += [_saved(example, [["^y$", "y", _long(rng)]], "relocat") for _ in range(max(2, cases // 100))]
    return out


def _field(rng: random.Random, firm: str) -> dict:
    label = rng.choice([*ASKED, *ASKED, *ASKED, rng.choice(LABELS)]).replace("{firm}", firm)
    kind = rng.choice(["text", "text", "textarea", "select", "radio", "checkbox", "checkboxes", "combobox", "buttons",
                       "number", "url", "date", "file", "email"])
    options = rng.choice([["Yes", "No"], ["Germany", "Poland", "Spain"], ["LinkedIn", "Other job boards", "Referral"],
                          rng.choice(OPTIONS), [f"option {i} " + "x" * 40 for i in range(rng.choice([12, 13, 41]))]])
    listed = kind in ("select", "radio", "checkboxes", "combobox", "buttons") or rng.random() < 0.05
    field = {"key": "#k", "label": label, "kind": kind, "required": rng.random() < 0.93,
             "options": options if listed else []}
    if rng.random() < 0.05:
        del field["options"]
    return field


def _item(rng: random.Random, qid: int, facts: list, saved: int) -> dict:
    fact = rng.choice(facts)
    answer = rng.choice([fact.statement, fact.statement, "Yes", "I ran Kubernetes at Google for 9 years.", None,
                         "I built  it\nin C++ on Linux.", "The provided facts do not mention a bonus.", "Germany"])
    source = rng.choice(["saved", "saved", "facts", "facts", "unknown", "guess"])
    return {"id": qid, "source": source, "saved": rng.choice([None, -1, *range(saved + 1), *range(saved)]),
            "answer": answer, "evidence": rng.choice([[fact.id], [fact.id], [], ["nope"], ["nope", fact.id]])}


def _left(conn: Any) -> dict:
    rows = lambda sql: [dict(r) for r in conn.execute(sql).fetchall()]  # noqa: E731
    return {
        "questions": rows("SELECT * FROM questions ORDER BY id"),
        "applications": rows("SELECT id, state, data_json FROM applications ORDER BY id"),
        "control": rows("SELECT key, value FROM control ORDER BY key"),
        "tasks": rows("SELECT type, payload_json, max_attempts, idempotency_key FROM tasks ORDER BY id"),
        "events": rows("SELECT ts, entity, entity_id, kind, actor, from_state, to_state, data_json FROM events "
                       "ORDER BY id"),
    }


def _call(op: list, conn: Any, clock: FakeClock, cfg: AppConfig, kb: Any) -> Any:
    name, *args = op
    if name == "record":
        return questions.record(conn, clock, *args)
    if name == "sweep":
        return questions.sweep(conn, clock, cfg, kb)
    if name == "auto":
        router = _Router(args[0])
        return [questions.auto_answer(conn, clock, cfg, router, kb), router.seen]
    if name in ("llm", "llm_task"):
        router = _Router(args[1])
        try:
            fn = questions.llm_answer if name == "llm" else questions.run_llm_task
            return [fn(conn, clock, cfg, args[0], router, kb), router.seen]
        except LLMUnavailable:
            return ["unavailable", router.seen]
    if name == "card":
        return questions.next_card(conn, clock, cfg, *args)
    if name in ("answer", "answer_selection", "undo"):
        return getattr(questions, name)(conn, clock, cfg, *args)
    if name == "queue_llm":
        questions.queue_llm_task(conn, clock, cfg, *args)
    if name in ("untried", "awaiting_text"):
        return getattr(questions, name)(conn)
    if name == "open":
        return [questions.open_ids(conn), questions.open_ids(conn, clock)]
    return getattr(questions, name)(conn, clock, *args)


def _scenario(rng: random.Random, ops: int) -> dict:
    extra = [{"topic": "form", "question_patterns": [p], "answer": a} for p, a in rng.sample(SAVED, rng.randrange(6))]
    answers = (KB / "answers.yaml").read_text(encoding="utf-8")
    if extra:
        body = yaml.safe_dump(extra, allow_unicode=True, width=1000)
        answers += "".join(f"  {line}\n" for line in body.splitlines())
    firms = [f for f in FIRMS if f]
    apps = [{"id": f"app:{i}", "company": rng.choice(firms), "source": rng.choice(["greenhouse", "linkedin_email"]),
             "state": rng.choice(["awaiting_approval", "awaiting_approval", "applied", "ready"])} for i in range(4)]
    data = {"dry_run_done": True, "form": {"unanswered": []}, "decision": {}, "notes": ["заметка"]}
    out: list = []
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        home = _home(tmp, answers)
        cfg, clock = _cfg(home), FakeClock(NOW)
        conn = open_db(":memory:", clock)
        for a in apps:
            conn.execute("INSERT INTO jobs(id, state, company, source, created_at, updated_at) "
                         "VALUES (?, 'x', ?, ?, '', '')", ("j" + a["id"], a["company"], a["source"]))
            conn.execute("INSERT INTO applications(id, job_id, state, idempotency_key, data_json, created_at, "
                         "updated_at) VALUES (?, ?, ?, ?, ?, '', '')",
                         (a["id"], "j" + a["id"], a["state"], a["id"], json.dumps(data, ensure_ascii=False)))
        for n in range(ops):
            clock.advance(rng.choice([1, 60, 700, 8000]))
            kb = kbmod.load(home / "kb")
            ids = [r[0] for r in conn.execute("SELECT id FROM questions")] or [1]
            qid = rng.choice([*ids, *ids, *questions.open_ids(conn), 99])
            fact = rng.choice(kb.facts).statement
            reply = rng.choice([None, {"answer": rng.choice([fact, fact, "Yes", "At Google I led 40 people in 2011.",
                                                             "The facts do not say anything about it."])}])
            if n < 3 or rng.random() < 0.12:
                a = rng.choice(apps)
                op = ["record", a["id"], a["company"], [_field(rng, a["company"]) for _ in range(rng.randrange(1, 7))]]
            else:
                kind = rng.choice(["sweep", "auto", "auto", "auto", "llm", "llm_task", "card", "card", "card", "answer",
                                   "answer", "answer", "answer_selection", "undo", "undo", "toggle", "toggle", "toggle",
                                   "later", "queue_llm", "skip", "ask_text", "awaiting_text", "untried",
                                   "nudge_due", "open"])
                items = {"items": [_item(rng, i, kb.facts, len(kb.answers)) for i in ids if rng.random() < 0.9]}
                args = {
                    "auto": lambda items=items: [rng.choice([None, items, items, items, items, items])],
                    "llm": lambda reply=reply, qid=qid: [qid, reply],
                    "llm_task": lambda reply=reply, qid=qid: [qid, reply],
                    "card": lambda: [rng.choice(["", "Готово."])],
                    "answer": lambda qid=qid: [qid, rng.choice(["Yes", " no ", "Blue: dark", "Germany; Spain",
                                                                "3", "", ";",
                                                               "Other", "it's\nfine", "Parsed from web", "LinkedIn"]),
                                               rng.random() < 0.8],
                    "toggle": lambda qid=qid: [qid, rng.randrange(4)],
                }
                default = [] if kind in ("sweep", "untried", "awaiting_text", "nudge_due", "open") else [qid]
                op = [kind, *(args[kind]() if kind in args else default)]
            try:
                got = _call(op, conn, clock, cfg, kb)
            except (LookupError, ValueError):
                got = "error"
            out.append([iso(clock.now()), op, got])
        left = _left(conn)
        conn.close()
        return {"answers": answers, "apps": apps, "data": data, "ops": out, "left": left, "file": _text(home)}


def build(cases: int = 250) -> dict:
    rng = random.Random(SEED)
    _Day.fixed = _Day(2026, 12, 23)
    labels = [(a.replace("{firm}", f), f) for a in ASKED for f in rng.sample(FIRMS, 2)]
    odd = "()[]{}?*+-|^$\\.&~# \t\n\r\v\f!\"%',/:;<=>@`_aБ1é\u00a0"
    labels += [("".join(rng.choices(odd, k=12)), rng.choice([None, "a", "(", "Б1"])) for _ in range(cases // 5)]
    labels += [(rng.choice(LABELS), rng.choice(FIRMS)) for _ in range(cases // 5)]
    with _calendar():
        return {
            "patterns": [[a, f, questions.pattern_for(a, f)] for a, f in labels],
            "work": [[a, bool(questions.WORK_ITEM.search(a))] for a in [
                *ASKED, "How much experience with IT assets (inventory, assignment, refresh, disposal)?",
                "Submitting your assignment", "Тестовое задание", "home test", "TAKE HOME"]],
            "files": _files(rng, cases),
            "scenarios": [_scenario(rng, 15) for _ in range(cases // 22)],
        }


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
