"""Golden answers of the CV tailoring (services/tailor.py) for the Rust version: plans, diffs, and whole runs with the
prompt variables, the files, the messages and the rows they leave.

    uv run python tools/rust_golden_tailor.py            # rewrite tests/fixtures/rust_golden_tailor.json
    uv run python tools/rust_golden_tailor.py --cases 2000 --out /tmp/big.json    # a larger run, not for the repo

`rust/crates/jobpipe-apply/tests/golden_tailor.rs` checks them; see tools/rust_golden.py. All people, firms and texts
are made up.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import random
import sys
import tempfile
from datetime import UTC, datetime
from pathlib import Path
from typing import Any
from unittest import mock

import yaml
from rust_golden import dump
from rust_golden_gates import _calendar, _Day

from jobpipe.adapters.notifier.telegram import RecordingNotifier
from jobpipe.adapters.storage.db import open_db
from jobpipe.clock import FakeClock, iso
from jobpipe.config.settings import AppConfig, LLMConfig, Paths, PolicyCfg, Secrets, Settings
from jobpipe.services import apply, render, tailor
from jobpipe.services.kb import KnowledgeBase
from jobpipe.services.llm_router import LLMUnavailable

REPO = Path(__file__).resolve().parents[1]
OUT = REPO / "tests" / "fixtures" / "rust_golden_tailor.json"
KB = REPO / "config.example" / "kb"
SEED = 20261227
NOW = datetime(2026, 12, 23, 6, 0, tzinfo=UTC)
DOWN = ["p/m: HTTP 400: down"]              # what the Rust router says of the same refusal

TECH = ["C++", "Go", "Rust", "Kafka", "C#", "Node.js", "Терраформ", "SQL", "gRPC", "OpenMP", "Ёлка"]
TAGS = ["hft", "search", "backend", "c++", "данные", "SQL", "a", "low latency"]
FIRMS = ["IMC", "Grafana Labs", "Ёлка и Ко", "Acme", None]
TITLES = ["C++ Engineer", "Senior Rust Developer", "Разработчик Go", "Backend / Search Engineer (m/f)"]
TEXTS = [
    "Low latency C++ for market making. Rust is a plus.",
    "We run Go services on Kubernetes with Grafana and Terraform.",
    "Rated 4.5 by our customers; 2 billion documents a day.", "Ищем разработчика: поиск, SQL, данные, ранжирование.",
    "Order-book simulator, OpenMP, perf, Linux.\n\nNode.js & C#.", "ёлка ЁЛКА Терраформ low latency search backend",
]
SAID = [
    "I would like to join {firm} as a {title}.", "At SearchCo I cut ranking p99 latency by 35%.", "{fact}", "{fact}.",
    "I have not used Rust in production yet.", "Your team runs Grafana and Terraform at scale.",
    "Меня заинтересовала позиция {title} в {firm}.", "Я не работал с Rust, но быстро учусь.",
]
LIES = ["I spent 9 years at Google building Rust systems that served 10 billion users.", "I hold a PhD from 2011.",
        "I used Terraform, which your team uses.", "Я 15 лет пишу на Java в Яндексе."]
LINES = ["a", "b", "c", "", "--", "++x", "-", "+", "- d", "Built it."]


def _example() -> dict:
    y = lambda name: yaml.safe_load((KB / f"{name}.yaml").read_text(encoding="utf-8"))  # noqa: E731
    return {"profile": y("profile"), **y("facts")}


def _some(rng: random.Random, items: list, most: int) -> list:
    return rng.sample(items, rng.randrange(min(most, len(items)) + 1))


def _kb(rng: random.Random) -> dict:
    roles = [{"id": f"r{i}", "employer": rng.choice(["SearchCo", "Ёлка и Ко", "O\"Neil & Sons"]),
              "title": "Инженер C++",
              "start": rng.choice(["2023-07", "2020", "2021-3-09"]), "end": rng.choice([None, "2024-9", "2024"]),
              "kind": rng.choice(["job", "project"]), "location": rng.choice([None, "Алматы"]),
              "stack": _some(rng, TECH, 2), "link": rng.choice([None, "https://example.com/x"])}
             for i in range(rng.randrange(1, 4))]
    facts = [{"id": f"f{i}", "statement": " ".join([rng.choice(["Built", "Ускорил"]), rng.choice(TECH), rng.choice(
                  ["search in 2 ms", "поиск на 35%", "for low latency trading", "\"as is\" \\ now"]), str(i)]),
              "phrasings": [f"Other wording {i}.{k}" for k in range(rng.randrange(3))],
              "role": rng.choice([None, *(r["id"] for r in roles)]), "contribution": rng.choice(["me", "team", "led"]),
              "kind": rng.choice(["achievement", "award", "project", "skill"]), "tech": _some(rng, TECH, 3),
              "tags": _some(rng, TAGS, 4)} for i in range(rng.randrange(1, 9))]
    skills = {g: _some(rng, TECH, 5) for g in _some(rng, ["Языки", "Systems", "a", "Z"], 4)}
    return {"profile": {"name": "Алия Тест", "headline": rng.choice(["", "C++ / backend engineer"]), "skills": skills},
            "roles": roles, "facts": facts}


def _plan(rng: random.Random, kb: dict) -> dict:
    ids = [f["id"] for f in kb["facts"]]
    bullets = [{"fact_id": rng.choice([*ids, *ids, *ids, "it's \"nope\""]), "phrasing": rng.choice([0, 0, 0, 1,
                                                                                                    2, 9, -1])}
               for _ in range(rng.choice([0, 2, 5, 9, 16]))]
    skills = [s for items in kb["profile"]["skills"].values() for s in items]
    return {
        "variant": rng.choice(["hft", "backend", "ru"]),
        "summary": rng.choice(["", " ", "C++ engineer.", "Ten years of Rust at Google.",
                               f" {kb['facts'][0]['statement']} "]),
        "bullets": bullets,
        "skills_order": [rng.choice([s, s.upper()]) for s in _some(rng, skills, 6)] + _some(rng, ["Cobol", "go"], 2),
        "requirements": [{"requirement": rng.choice(["low \"latency\"", "поиск"]), "fact_ids": _some(rng,
                                                                                                     [*ids, "x"], 3)}
                         for _ in range(rng.randrange(3))],
        "gaps": _some(rng, ["Rust", "Терраформ", "10+ years"], 3),
    }


def _letter(rng: random.Random, kb: dict, job: dict) -> str:
    fact = rng.choice(kb["facts"])["statement"]
    said = [s.format(firm=job["company"], title=job["title"], fact=fact) for s in _some(rng, SAID, 4)]
    if rng.random() < 0.4:
        said.insert(rng.randrange(len(said) + 1), rng.choice(LIES))
    if rng.random() < 0.15:
        said += [rng.choice(["и, так; далее", "well, and so; on,"])] * rng.randrange(40, 80)
    return rng.choice([" ", "\n\n", "  "]).join(said) + rng.choice(["", " \n"])


class _Router:
    """Gives the replies in turn; None: no provider answered. The variables are kept."""

    def __init__(self, replies: list):
        self.replies, self.seen = list(replies), []

    def complete(self, task: str, variables: dict, schema: Any = None, personal: bool = False) -> Any:
        assert personal
        self.seen.append([task, dict(variables)])
        reply = self.replies.pop(0)
        if reply is None:
            raise LLMUnavailable(task, DOWN)
        return type("C", (), {"data": schema.model_validate(reply)})()


class _Replies(_Router):
    """Makes the replies up as they are asked for."""

    def __init__(self, rng: random.Random, kb: dict, jobs: dict):
        super().__init__([])
        self.rng, self.kb, self.jobs, self.given = rng, kb, jobs, []

    def complete(self, task: str, variables: dict, schema: Any = None, personal: bool = False) -> Any:
        job = next(j for j in self.jobs if variables["job"].startswith(j["title"]))
        reply: Any = _plan(self.rng, self.kb) if task == "tailor" else {"letter": _letter(self.rng, self.kb, job)}
        if self.rng.random() < (0.2 if task == "tailor" else 0.08):
            reply = None
        self.replies = [reply]
        self.given.append(reply)
        return super().complete(task, variables, schema, personal)


def _tables(conn: Any) -> dict:
    rows = lambda sql: [dict(r) for r in conn.execute(sql).fetchall()]  # noqa: E731
    return {
        "applications": rows("SELECT id, state, data_json FROM applications ORDER BY id"),
        "events": rows("SELECT ts, entity, entity_id, kind, actor, from_state, to_state, data_json FROM events "
                       "ORDER BY id"),
    }


def _run(rng: random.Random, kb: dict) -> dict:
    jobs = []
    for i in range(rng.randrange(1, 5)):
        data = {"description": rng.choice(["", " ".join(rng.choices(TEXTS, k=rng.choice([1, 1, 2, 3, 65])))]),
                "lang": rng.choice(["en", "ru", None]), "label": {"score": rng.choice([60, 85, 95]), "track": "hft"}}
        jobs.append({"id": f"gh:x:{i}/ж", "company": rng.choice(FIRMS[:4]), "title": f"{rng.choice(TITLES)} {i}",
                     "location": rng.choice([None, "", "Berlin"]), "state": "shortlisted", "data": data,
                     "url": f"https://boards.greenhouse.io/x/jobs/{i}",
                     "app": rng.choice(["draft", "draft", "draft", "blocked", "applied", None]),
                     "app_data": rng.choice([{"manual": False}, {"manual": True}, {"approved_cv": True, "x": 1}])})
    policy = {"auto_approve_min_score": rng.choice([None, 80]),
              "company_caps": rng.choice([{}, {"acme": {"max": 0, "days": 9}, "imc": {"max": 1, "days": 60},
                                               "default": {"max": 2, "days": 60}}])}
    given = {"kb": json.dumps(kb, ensure_ascii=False), "jobs": jobs, "policy": policy, "llm_plan": rng.random() < 0.8,
             "limit": rng.choice([1, 10, 10])}
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        home, clock = Path(tmp), FakeClock(NOW)
        paths = Paths(home=home, config_dir=home / "config", data_dir=home / "data", db_path=home / "data" / "t.db",
                      prompts_dir=REPO / "prompts", secrets_file=home / "none")
        cfg = AppConfig(paths=paths, settings=Settings(), llm=LLMConfig(), secrets=Secrets({}),
                        policy=PolicyCfg.model_validate(policy))
        cfg.settings.tailor.llm_plan = given["llm_plan"]
        conn = open_db(":memory:", clock)
        apply._SENT_CACHE.update(at=None, db=None, rows=[])     # else it takes this database for the last one
        for i, j in enumerate(jobs):
            conn.execute("INSERT INTO jobs(id, state, company, title, location, url, source, kind, data_json, "
                         "created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, 'greenhouse', 'ats', ?, '', '')",
                         (j["id"], j["state"], j["company"], j["title"], j["location"], j["url"],
                          json.dumps(j["data"], ensure_ascii=False)))
            if j["app"]:
                data = {**j["app_data"], **({"blocked": ["tech: Rust"]} if j["app"] == "blocked" else {})}
                conn.execute("INSERT INTO applications(id, job_id, state, idempotency_key, data_json, created_at, "
                             "updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
                             (f"app:{j['id']}", j["id"], "draft" if j["app"] == "blocked" else j["app"], j["id"],
                              json.dumps(data), f"2026-12-0{i + 1}", iso(NOW)))
        router, chat = _Replies(rng, kb, jobs), RecordingNotifier()
        with mock.patch.object(render, "tectonic_available", lambda: False):
            done = tailor.run(conn, clock, cfg, KnowledgeBase.model_validate(kb), router, chat, limit=given["limit"])
        files = {}
        for f in sorted((home / "data").rglob("*.*")):
            text = f.read_bytes()
            files[f.relative_to(home).as_posix()] = hashlib.sha256(text).hexdigest() if f.suffix == ".tex" \
                else text.decode()
        out = {**given, "replies": router.given, "calls": router.seen,
               "results": [[r.app_id, r.ok, r.blocked, r.notes, r.artifacts, r.llm_unavailable] for r in done],
               "messages": chat.messages, "buttons": chat.buttons, "sent": chat.files, "files": files,
               "left": _tables(conn)}
        conn.close()
        return json.loads(json.dumps(out).replace(home.as_posix(), "@home"))


def _clean(kb: dict, plan: dict, text: str) -> list:
    got, notes = tailor.clean_plan(KnowledgeBase.model_validate(kb), tailor.TailorPlan.model_validate(plan), text)
    return [json.dumps(kb, ensure_ascii=False), plan, text, [got.model_dump(), notes]]


def _diff(canon: list[str], chosen: list[str]) -> list:
    facts = [{"id": str(i), "statement": s} for i, s in enumerate(canon)]
    return [facts, chosen, tailor.cv_diff(KnowledgeBase.model_validate({"profile": {"name": "x"},
                                                                        "facts": facts}), chosen)]


def build(cases: int = 90) -> dict:
    rng = random.Random(SEED)
    _Day.fixed = _Day(2026, 12, 23)
    kbs = [_example(), *(_kb(rng) for _ in range(max(3, cases // 10)))]
    texts = lambda: " ".join(_some(rng, TEXTS, 3))  # noqa: E731
    canon = [f["statement"] for f in kbs[0]["facts"]]
    with _calendar():
        return {
            "fallback": [[json.dumps(kb, ensure_ascii=False), t, n, tailor.fallback_plan(
                KnowledgeBase.model_validate(kb), t, n).model_dump()]
                for kb in kbs[:3] for n in (2, 8) for t in (texts(), texts(), "Market making C++ low latency, OpenMP")],
            "clean": [_clean(kb, _plan(rng, kb), texts()) for kb in rng.choices(kbs[1:], k=cases // 5)],
            "diff": [_diff(canon, rng.sample(canon, 4)), _diff(canon, canon), _diff(canon, []), _diff([], ["a"]), *(
                _diff(rng.choices(LINES, k=rng.randrange(9)), rng.choices(LINES, k=rng.randrange(9)))
                for _ in range(cases // 2))],
            "runs": [_run(rng, rng.choice(kbs)) for _ in range(cases // 5)],
        }


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    ap.add_argument("--cases", type=int, default=90)
    ap.add_argument("--out", type=Path, default=OUT)
    args = ap.parse_args(argv)
    args.out.write_text(dump(build(args.cases)), encoding="utf-8", newline="\n")
    print(f"wrote {args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
