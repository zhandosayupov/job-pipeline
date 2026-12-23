"""Golden answers for what the owner sees in Telegram (ADR 0049): cards, limits, dashboard, status, funnel, mute.

    uv run python tools/rust_golden_cards.py            # rewrite tests/fixtures/rust_golden_cards.json
    uv run python tools/rust_golden_cards.py --cases 5000 --out /tmp/big.json    # a larger run, not for the repo

A scenario is a small database (its rows are in the file, so Rust loads the same), a config, and a list of calls with
the answer of each; at the end the tables themselves are compared. The Rust side is
`rust/crates/jobpipe-apply/tests/golden_cards.rs`. Every name and text is made up.
"""
from __future__ import annotations

import argparse
import json
import random
import sqlite3
import sys
import tempfile
from datetime import UTC, datetime, timedelta
from pathlib import Path
from unittest import mock

import yaml
from rust_golden import dump

import jobpipe.clock
from jobpipe.adapters.storage.db import open_db
from jobpipe.bot import status
from jobpipe.clock import FakeClock, iso
from jobpipe.config.settings import (
    AppConfig,
    FiltersCfg,
    LabelCfg,
    LLMConfig,
    Paths,
    PolicyCfg,
    ProtectedCfg,
    QueueCfg,
    Secrets,
    Settings,
)
from jobpipe.domain import states
from jobpipe.domain.errors import InvalidTransition, StaleState
from jobpipe.services import apply, cards, control, dashboard, funnel, mute, queue
from jobpipe.services import protected as prot
from jobpipe.services.text import norm_company

REPO = Path(__file__).resolve().parents[1]
OUT = REPO / "tests" / "fixtures" / "rust_golden_cards.json"
SEED = 20261224
NOW = datetime(2026, 11, 26, 6, 0, tzinfo=UTC)

HOSTS = ["boards.greenhouse.io", "job-boards.eu.greenhouse.io", "greenhouse.io", "notgreenhouse.io", "jobs.lever.co",
         "jobs.eu.lever.co", "x.jobs.lever.co", "lever.co", "jobs.ashbyhq.com", "ashbyhq.com.example.com", "hh.kz",
         "almaty.hh.kz", "HH.RU", "hh.ru.", "example.com", "careers.example.com", "[::1]", "localhost", ""]
URL_ODD = ["", "not a url", "//hh.kz/vacancy/1", "/vacancy/1", "mailto:jobs@example.com", "https:///x", "https:hh.kz",
           "http://hh.kz:443/x", "https://user:pw@hh.kz/x", "https://a@b@hh.kz/", "https://hh.kz?x=1",
           "https://hh.kz#f", "  https://hh.kz/x", "\thttps://hh.\nkz/x", "HTTPS://Boards.Greenhouse.IO/acme/jobs/1", "https://hh.kz\\x",
           "https://example.com/?u=https://hh.kz/1", "https://пример.example/вакансия", "1https://hh.kz/", "a:b//hh.kz",
           "https://hh.kz:abc/", "https://[::1]:80/x", "javascript:alert(1)", "https://@/", "https://:80/"]
JOB_IDS = ["greenhouse:acme:123", "greenhouse:acme:12a", "greenhouse:acme:", "greenhouse::123", "greenhouse:acme",
           "acme:123", "123", "greenhouse:acme:1:2", "greenhouse:acme:007", "lever:acme:1"]
SOURCES = ["greenhouse", "lever", "ashby", "hh", "hn", "telegram", None, ""]

MUTE = ["", "  ", "30m", "2h", "1.5ч", "1,5 часа", "45 мин", "90min", "1d", "3д", "до 18:00", "until 18:00",
        "till 9:05", "18:00", "18.00", "до18:00", "ДО 10:00", "Until 0:00", "23:59", "24:00", "25:00", "до 18:61",
        "18:0", "abc", "0m", "0.001m", "0h", "-5m", "2 weeks", "h", "2 hours", "1 месяц", "1 month", "10 минут",
        "2 дня", "1 день", "3 часа",
        "1H", "1Ч", "5М", "1.d", "1. d", ".5h", "0,5h", "1.55555m", "11:00", "11:01", "10:59", "до", "until",
        "until 5m", "1h30m", "1ч 30м", "30", "30 s", "1е", "2 h\n", "1441m", "24h", "24.01h"]
ZONES = ["Asia/Almaty", "UTC", "Europe/Berlin", "America/New_York", "Asia/Kolkata"]

COMPANIES = ["Acme", "ACME ", "acme", "Acme Inc.", "Globex", "globex", "Ромашка", "РОМАШКА", "ООО Ромашка", "Initech",
             "Umbrella GmbH", "Hooli", "", None]
TITLES = ["C++ Engineer", "Senior Backend Engineer", "Инженер C++", "Staff SRE", "Go developer <b>", "Quant \"Dev\""]
URLS = ["https://boards.greenhouse.io/acme/jobs/1", "https://jobs.lever.co/globex/2", "https://jobs.ashbyhq.com/i/3",
        "https://hh.kz/vacancy/4", "https://example.com/careers/5", "https://careers.example.com/6", ""]
LOCATIONS = ["Berlin, Germany", "Алматы", "Remote", "", None]
TEXTS = ["We need 5+ years of experience in C++.", "Опыт работы от 3 лет.", "Minimum 10 years of experience required.",
         "A nice team.", "", None]
ERRORS = ["TimeoutError: page", "ошибка сети " * 9, "superseded", None, ""]
FLAGS = ["mute.until", "paused", "dry_run.hh", "dry_run.greenhouse", "dry_run.lever", "dry_run.ashby",
         "blocked.hits.example.com"]
APP_STATES = sorted(states.MACHINES["application"][0])


def _when(rng: random.Random, days: float = 30) -> str:
    return iso(NOW - timedelta(seconds=rng.randrange(int(days * 86400))))


def _label(rng: random.Random) -> dict:
    pick = rng.choice
    label = {"score": pick([rng.randrange(20, 100), 60, 75, 80]), "action": pick(["apply", "maybe", "skip"]),
             "track": pick(["hft", "bigtech", "infra", "cpp", "backend", "local", "other", "odd"]),
             "level": pick(["junior", "middle", "senior", "staff", "unknown"]),
             "visa": pick(["explicit", "relocation_only", "no", "unknown"]),
             "remote_scope": pick(["kz", "worldwide", "emea", "listed", "unknown", "n/a"]),
             "breakdown": {"level": rng.randrange(25), "stack": rng.randrange(30), "legal": rng.randrange(26),
                           "comp": rng.randrange(10), "fresh": rng.randrange(10)}}
    for key, values in (("reason", ["Подходит: C++ и Linux", "", None]), ("resume_variant", ["hft", "backend", ""]),
                        ("visa_evidence", ["visas: yes", None]), ("remote_evidence", ["work from anywhere", None])):
        if rng.random() < 0.6:
            label[key] = pick(values)
    for key in ("track", "score", "breakdown", "action"):
        if rng.random() < 0.03:
            del label[key]
    return label


def _job(rng: random.Random, i: int) -> dict:
    pick = rng.choice
    source = pick(SOURCES)
    data = {}
    if rng.random() < 0.93:
        data["label"] = _label(rng)
    if rng.random() < 0.3:
        data["req_years"] = pick([None, 0, 2, 3, 6, 8, 12])
    if rng.random() < 0.6:
        data["description"] = pick(TEXTS)
    if rng.random() < 0.15:
        data["later_at"] = _when(rng, 2)
    if rng.random() < 0.15:
        data["card_sent"] = True
    posted = pick([_when(rng, 60), _when(rng, 20)[:10], _when(rng, 9)[:19], _when(rng, 9)[:19] + "+05:00",
                         "yesterday", "", None])
    return {"id": f"{source or 'x'}:acme:{i}", "source": source, "state": pick(["shortlisted"] * 7 + ["labeled",
            "skipped", "dropped", "closed"]), "protected": int(rng.random() < 0.25), "company": pick(COMPANIES),
            "title": pick([*TITLES, None]), "url": pick(URLS), "location": pick(LOCATIONS),
            "country": pick(["DE", "kz", "", None]), "posted_at": posted, "data_json": data,
            "created_at": _when(rng), "updated_at": _when(rng)}


def _app(rng: random.Random, job: dict) -> dict:
    data = {}
    for key, share, value in (("platform", 0.8, rng.choice(["hh", "greenhouse", "generic", None])),
                              ("manual", 0.3, rng.random() < 0.5), ("approved_cv", 0.4, rng.random() < 0.6),
                              ("owner_manual", 0.4, rng.random() < 0.7), ("later_at", 0.2, _when(rng, 2)),
                              ("blocked", 0.2, rng.choice([[], ["a number the KB does not have"]])),
                              ("notes", 0.2, ["заметка"]), ("unknown_key", 0.1, {"kept": [1, None]})):
        if rng.random() < share:
            data[key] = value
    attempt = rng.choice(["", "", ":r1"])
    return {"id": f"app:{job['id']}{attempt}", "job_id": job["id"],
            "state": rng.choice(APP_STATES + ["ready"] * 5 + ["draft", "tailoring", "applied"] * 2),
            "idempotency_key": f"apply:{norm_company(job['company']) or 'unknown'}:{job['id']}{attempt}",
            "data_json": data, "created_at": _when(rng), "updated_at": _when(rng)}


def _tables(rng: random.Random) -> dict[str, list[dict]]:
    pick = rng.choice
    jobs = [_job(rng, i) for i in range(rng.randrange(4, 14))]
    taken = rng.sample(jobs, rng.randrange(len(jobs)))
    apps = {a["id"]: a for a in (_app(rng, j) for j in taken)}
    apps = list(apps.values())
    events, convs, messages = [], [], []
    for i, a in enumerate(apps):
        for state in pick([[], ["submitting"], ["submitting", "applied"], ["applied"], ["ready"]]):
            events.append({"ts": _when(rng, pick([0.5, 30])), "entity": "application", "entity_id": a["id"],
                           "kind": "transition", "to_state": state, "actor": "worker"})
        if rng.random() < 0.4:
            convs.append({"id": f"c{i}", "application_id": a["id"], "channel": "gmail", "created_at": _when(rng),
                          "state": pick(["draft_ready", "closed", "waiting"]), "updated_at": _when(rng)})
            messages.append({"id": f"m{i}", "conversation_id": f"c{i}", "channel": "gmail", "direction": "in",
                             "ext_id": str(i), "ts": _when(rng), "category": pick(["ack", "offer", None]),
                             "created_at": _when(rng)})
    some = lambda most: range(rng.randrange(most + 1))  # noqa: E731
    models = [("groq", "llama-x"), ("gemini", "flash-y"), ("gemini", "pro-z"), ("cli", "")]
    flags = {"mute.until": iso(NOW + timedelta(minutes=rng.randrange(-300, 300))), "paused": pick("01"),
             "blocked.hits.example.com": f"{_when(rng, 2)}|{rng.randrange(5)}"}
    return {
        "jobs": jobs, "applications": apps, "events": events, "conversations": convs, "messages": messages,
        "questions": [{"pattern": f"p{i}", "label": "Why us?", "kind": "text", "created_at": _when(rng),
                       "state": pick(["open", "answered", "skipped"])} for i in some(3)],
        "tasks": [{"type": pick(["collect", "tailor"]), "status": pick(["pending", "running", "done", "dead"]),
                   "max_attempts": 3, "next_run_at": iso(NOW + timedelta(minutes=rng.randrange(-90, 90))),
                   "last_error": pick([*ERRORS, queue.SUPERSEDED.replace("%", " by 7")]), "created_at": _when(rng),
                   "updated_at": _when(rng)} for _ in some(8)],
        "side_effects": [{"key": f"k{i}", "kind": pick(["submit", "hh_raise"]),
                          "status": pick(["planned", "done", "unknown", "failed"]),
                          "notified_at": pick([None, _when(rng)]), "created_at": _when(rng),
                          "updated_at": _when(rng)} for i in some(4)],
        "runs": [{"command": pick(["run queue", "bot"]), "pid": 4000 + i, "host": pick(["@host", "other"]),
                  "status": pick(["running", "ok", "failed", "killed", "stopped"]), "started_at": _when(rng, 1),
                  "finished_at": pick([None, _when(rng, 1)])} for i in some(6)],
        "llm_calls": [dict(zip(("provider", "model"), pick(models), strict=True), ts=_when(rng, 1), task="label",
                           prompt_version="1", status=pick(["ok", "ok", "error"]), tokens_in=rng.randrange(900),
                           tokens_out=rng.randrange(90)) for _ in some(8)],
        "provider_state": [{"provider": p, "cooldown_until": pick([None, iso(NOW + timedelta(minutes=9)), _when(rng)]),
                            "breaker_until": pick([None, iso(NOW + timedelta(minutes=50)), _when(rng)])}
                           for p in ("groq", "gemini")[:rng.randrange(3)]],
        "source_runs": [{"source": pick(["hn", "lever", "hh"]), "started_at": _when(rng),
                         "status": pick(["ok", "partial", "blocked", "error", "skipped"])} for _ in some(5)],
        "workers": [{"id": f"laptop-{i}", "last_seen": iso(NOW - timedelta(seconds=pick([20, 179, 180, 181]) + i)),
                     "info_json": pick([{}, {"state": "idle"}, {"why": "капча", "state": "wait"}, {"why": ""}])}
                    for i in some(2)],
        "control": [{"key": k, "value": flags.get(k, pick("01")), "updated_at": _when(rng)}
                    for k in FLAGS if rng.random() < 0.4],
        "held_messages": [{"created_at": _when(rng, 0.1), "text": f"тревога {i}", "n": rng.randrange(1, 4)}
                          for i in some(2)],
    }


def _config(rng: random.Random) -> dict:
    pick = rng.choice
    return {
        "timezone": pick(ZONES),
        "label": {"todo_min_score": pick([40, 60]), "protected_min_score": pick([35, 60]),
                  "senior_tracks": pick([None, [], ["hft", "cpp"]]), "min_legal": pick([None, 9, 12])},
        "policy": {"auto_approve_min_score": pick([None, 60, 75, 75]), "auto_approve_per_run": pick([1, 3, 10]),
                   "company_caps": pick([{}, {"default": {"max": 1, "days": 30}}, {"acme": {"max": 2, "days": 10},
                                               "ромашка": {"max": 1, "days": 60}, "default": {"max": 5, "days": 90}}])},
        "filters": {"max_required_years": pick([None, 4, 6]), "years_exceptions": pick([[], ["Globex", "SRE"]])},
        "protected": pick([[], [{"name": "Acme", "aliases": ["Acme Labs"], "reason": "target_tier1"}],
                                 [{"name": "Ромашка", "until": "2030-01-01"}, {"name": "Old", "until": "2020-01-01"},
                                  {"name": "Hooli", "domains": ["careers.example.com"]}]]),
    }


def _calls(rng: random.Random, db: dict) -> list[list]:
    """Reads at both ends, the owner's taps between them."""
    pick = rng.choice
    jobs, apps = len(db["jobs"]), len(db["applications"])
    ids = [j["id"] for j in db["jobs"]]
    named = [i for i, j in enumerate(db["jobs"], 1) if j["company"]]
    reads = [["todo", False], ["todo", True], ["dashboard"], ["status"], ["pending"], ["funnel"],
             ["cap", [a["id"] for a in db["applications"]]], ["applied_today"], ["host_paused", "example.com"]]

    def tap() -> list:
        job = rng.randrange(1, jobs + 2)
        kind = pick(["job", "job", "job", "undo", "undo", "later", "app", "app", "restart", "auto", "cards", "regate",
                           "rate", "rating", "summary", "refusal", "advance", "refresh", "refresh"])
        if kind == "job":
            action = pick(["go", "go", "draft", "skip", "prot", "odd"])
            return [kind, action, pick(named) if action == "prot" and named else job]
        if kind == "undo":
            action = pick(["go", "draft", "skip", "prot", "later", "odd"])
            return [kind, action, pick(named) if action == "prot" and named else job]
        return {"later": [kind, job], "app": [kind, pick(["ok", "redo", "cancel", "odd"]), rng.randrange(1, apps + 2)],
                "restart": [kind, rng.random() < 0.5], "auto": [kind, rng.random() < 0.8],
                "cards": [kind, rng.sample(ids, rng.randrange(len(ids) + 1)), pick([60, 80]), pick([1, 3, 10])],
                "regate": [kind, rng.random() < 0.3], "rate": [kind, job, pick(["up", "down"])],
                "rating": [kind, rng.random()], "summary": [kind, rng.sample(ids, rng.randrange(len(ids) + 1))],
                "refusal": [kind, "example.com"], "advance": [kind, pick([1, 60, 4000, 90000])],
                "refresh": [kind, pick([None, None, "gone", "later"])]}[kind]

    return [*reads, *(tap() for _ in range(rng.randrange(4, 12))), *reads[:3]]


class _Chat:
    """Keeps what was sent. `ends` is the forced outcome of the next edits."""

    def __init__(self) -> None:
        self.sent: list = []
        self.ends: str | None = None
        self.ids: list[int] = []

    def send(self, text, *, silent=False, buttons=None) -> bool:
        self.sent.append(["send", text, buttons or []])
        return True

    def send_file(self, path, caption="") -> bool:
        self.sent.append(["file", Path(path).name, caption])
        return True

    def post(self, text, *, buttons=None, silent=False) -> int:
        self.ids.append(1000 + len(self.ids))
        self.sent.append(["post", text, buttons or []])
        return self.ids[-1]

    def edit(self, message_id, text, buttons=None) -> bool | None:
        if self.ends:
            return {"gone": False, "later": None}[self.ends]
        self.sent.append(["edit", text, buttons or []])
        return message_id in self.ids

    def pin(self, message_id) -> bool:
        self.sent.append(["pin", message_id])
        return True


class _Pick:
    """`random.Random.choice` with a given number in [0, 1)."""

    def __init__(self, at: float) -> None:
        self.at = at

    def choice(self, rows: list):
        return rows[int(self.at * len(rows))]


def _load(conn: sqlite3.Connection, db: dict[str, list[dict]]) -> None:
    host = control.socket.gethostname()
    for table, rows in db.items():
        for row in rows:
            values = [json.dumps(v, ensure_ascii=False) if isinstance(v, dict) else host if v == "@host" else v
                      for v in row.values()]
            conn.execute(f"INSERT INTO {table} ({', '.join(row)}) VALUES ({', '.join('?' * len(row))})", values)


def _rows(conn: sqlite3.Connection) -> dict:
    def rows(sql: str) -> list[list]:
        return [[json.loads(v) if isinstance(v, str) and v.startswith("{") else v for v in r]
                for r in conn.execute(sql)]

    return {
        "jobs": rows("SELECT id, state, protected, data_json, updated_at FROM jobs ORDER BY rowid"),
        "applications": rows("SELECT id, job_id, state, idempotency_key, data_json, created_at, updated_at "
                             "FROM applications ORDER BY rowid"),
        "events": rows("SELECT ts, entity, entity_id, kind, from_state, to_state, actor, data_json FROM events "
                       "ORDER BY id"),
        "control": rows("SELECT key, value, updated_at FROM control ORDER BY key"),
    }


def _app_cfg(cfg: dict, home: Path) -> AppConfig:
    paths = Paths(home=home, config_dir=home / "config", data_dir=home, db_path=home / "t.db", prompts_dir=home,
                  secrets_file=home / "none")
    return AppConfig(paths=paths, settings=Settings(timezone=cfg["timezone"], label=LabelCfg(**cfg["label"])),
                     llm=LLMConfig(), policy=PolicyCfg(**cfg["policy"]), filters=FiltersCfg(**cfg["filters"]),
                     secrets=Secrets({}))


def _answer(call: list, conn, clock: FakeClock, cfg: AppConfig, chat: _Chat):
    apply._SENT_CACHE.update(at=None)          # it misses a change within one second; Rust has no such cache
    kind, args = call[0], call[1:]
    chat.sent.clear()
    if kind == "todo":
        return [[r["id"] for r in cards.todo_rows(conn, cfg, args[0])],
                cards.todo_card(conn, cfg, note="было", undo=("go", 3), protected=args[0])]
    if kind == "summary":
        return cards.label_summary(conn, cfg, args[0])
    if kind == "dashboard":
        return dashboard.build(conn, cfg, clock)
    if kind == "refresh":
        chat.ends = args[0]
        return [dashboard.refresh(conn, cfg, clock, chat), chat.sent[:]]
    if kind == "status":
        tasks = queue.Queue(conn, clock, QueueCfg())
        return status.render(status.gather(conn, clock, tasks, cfg.settings.timezone, None))
    if kind == "pending":
        return [[r["rowid"], r["id"], r["state"], r["company"], r["title"], r["url"]] for r in apply.pending_rows(conn)]
    if kind == "funnel":
        return funnel.render(funnel.funnel(conn), funnel.submit_unknown(conn))
    if kind == "cap":
        return [apply.cap_allows(conn, clock, cfg, a) for a in args[0]]
    if kind == "applied_today":
        return [apply._applied_today(conn, clock, cfg, p) for p in ("hh", "greenhouse", "generic")]
    if kind == "host_paused":
        return apply.host_paused(conn, clock, args[0])
    if kind == "refusal":
        return apply._note_refusal(conn, clock, args[0])
    if kind == "advance":
        return clock.advance(args[0])
    if kind == "job":
        return cards.handle_job_action(conn, clock, cfg, *args)
    if kind == "undo":
        return cards.undo_job_action(conn, clock, cfg, *args)
    if kind == "app":
        return cards.handle_app_action(conn, clock, *args)
    if kind == "later":
        return cards.todo_later(conn, clock, args[0])
    if kind == "restart":
        return cards.todo_restart(conn, args[0])
    if kind == "auto":
        return cards.auto_approve(conn, clock, cfg, create=args[0])
    if kind == "cards":
        return [cards.send_cards(conn, chat, *args), chat.sent[:]]
    if kind == "regate":
        r = funnel.regate(conn, clock, cfg, dry_run=args[0])
        return [r.checked, r.skipped, r.reasons]
    if kind == "rate":
        return cards.record_rating(conn, clock, *args)
    if kind == "rating":
        return cards.next_rating_card(conn, _Pick(args[0]))
    if kind == "app_card":
        return [cards.send_application_card(conn, chat, args[0]), chat.sent[:]]
    raise AssertionError(kind)


def _run(scenario: dict) -> dict:
    """The scenario with the answer of each call and the rows that are new or changed after them."""
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        home, clock = Path(tmp), FakeClock(NOW)
        cfg = _app_cfg(scenario["cfg"], home)
        prot.save_file(home / "config" / "protected.yaml", ProtectedCfg(companies=scenario["cfg"]["protected"]))
        for name, text in scenario.get("files", {}).items():
            (home / name).write_bytes(text.encode())
        db = json.loads(json.dumps(scenario["db"]).replace("@home", home.as_posix()))
        conn = open_db(home / "t.db", clock)
        try:
            _load(conn, db)
            before = _rows(conn)
            chat, answers = _Chat(), []
            with mock.patch.object(jobpipe.clock, "SystemClock", lambda: clock):   # todo_rows takes no clock
                for call in scenario["calls"]:
                    try:
                        answers.append(_answer(call, conn, clock, cfg, chat))
                    except (InvalidTransition, StaleState) as e:
                        answers.append({"error": type(e).__name__})
                    answers[-1] = json.loads(json.dumps(answers[-1]))
            left = {t: [r for r in rows if r not in before[t]] for t, rows in _rows(conn).items()}
            left["protected"] = [{k: str(v) if k == "until" else v for k, v in e.items()} for e in yaml.safe_load(
                (home / "config" / "protected.yaml").read_text(encoding="utf-8"))["companies"]]
        finally:
            conn.close()
        out = json.dumps({**scenario, "answers": answers, "left": left})
        return json.loads(out.replace(home.as_posix(), "@home"))


def _scenario(rng: random.Random) -> dict:
    db = {k: v for k, v in _tables(rng).items() if v}
    db.setdefault("applications", [])
    return {"cfg": _config(rng), "db": db, "calls": _calls(rng, db)}


def _app_card(rng: random.Random) -> dict:
    """One application with its files."""
    pick = rng.choice
    job = _job(rng, 1) | {"id": "x:acme:1"}
    plan = {"summary": pick(["Инженер C++", "", None]), "diff": ["ю" * pick([9, 200]), *["- x"] * rng.randrange(15)],
            "plan": pick([{}, None, {"gaps": [f"пробел {i}" for i in range(rng.randrange(8))]}])}
    files = {"plan.json": json.dumps(plan, ensure_ascii=False), "letter.md": pick(["Hello,\r\n\r\nбуду рад", "x\n"])}
    kinds = {"plan": pick(["plan.json", "gone.json"]), "letter": "letter.md", "pdf": "cv.pdf", "tex": "cv.tex"}
    data = {"artifacts": {k: f"@home/{v}" for k, v in kinds.items() if rng.random() < 0.7},
            "notes": [f"заметка {i}" for i in range(rng.randrange(8))]}
    app = {"id": "a1", "job_id": job["id"], "state": "ready", "idempotency_key": "k", "data_json": data,
           "created_at": iso(NOW), "updated_at": iso(NOW)}
    return {"cfg": _config(rng) | {"protected": []}, "files": files, "db": {"jobs": [job], "applications": [app]},
            "calls": [["app_card", "a1"]]}


def _muted(arg: str, now: datetime, tz: str) -> list:
    try:
        end = iso(mute.parse(arg, now, tz))
    except ValueError:
        end = None
    return [arg, iso(now), tz, end]


def _urls(rng: random.Random, cases: int) -> list[list]:
    made = [f"{rng.choice(['https://', 'http://', 'HTTPS://', '//', ''])}{rng.choice(HOSTS)}"
            f"{rng.choice(['', ':443', '/', '/jobs/1', '?gh_jid=1', '#x'])}" for _ in range(cases)]
    return [[u, s, apply.platform_of(u, s)] for u in [*URL_ODD, *made] for s in (rng.choice(SOURCES), None)]


def build(cases: int = 250) -> dict:
    rng = random.Random(SEED)
    days = [NOW + timedelta(minutes=rng.randrange(400 * 1440)) for _ in range(max(2, cases // 50))]
    spans = [0, 29, 30, 31, 89, 90, 91, 150, 210, 3569, 3570, 3600, 5400, 7200, 86400, *(rng.randrange(90000)
             for _ in range(cases // 10))]
    ids = [{"id": i, "source": s, "url": "https://example.com/1"} for i in JOB_IDS for s in ("greenhouse", "lever")]
    return {
        "platform": _urls(rng, cases),
        "form_url": [[j["id"], j["source"], j["url"], apply.form_url(j)] for j in ids],
        "mute": [_muted(a, now, tz) for a in MUTE for now, tz in [(NOW, "Asia/Almaty"), *((d, rng.choice(ZONES))
                 for d in days)]],
        "span": [[s, mute.span(timedelta(seconds=s))] for s in spans],
        "captcha": [[k, apply.captcha_name(k)] for k in [*apply.CAPTCHA_NAMES, "unknown", "", None]],
        "needs_human": [[e, sorted(states.states_tagged(e, states.Attention.NEEDS_HUMAN))]
                        for e in ("job", "application", "conversation")],
        "app_cards": [_run(_app_card(rng)) for _ in range(cases // 25)],
        "scenarios": [_run(_scenario(rng)) for _ in range(cases // 20)],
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
