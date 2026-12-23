"""Golden answers for services/live.py (ADR 0054): companies with a live process, and the daily list of open replies.

    uv run python tools/rust_golden_live.py             # rewrite tests/fixtures/rust_golden_live.json
    uv run python tools/rust_golden_live.py --cases 5000 --out /tmp/big.json     # a larger run, not for the repo

Each case is a small database and protected.yaml, then a few calls in a row. The Rust side is
`rust/crates/jobpipe-apply/tests/golden_live.rs`. Every name and address is made up.
"""
from __future__ import annotations

import argparse
import json
import random
import sys
import tempfile
from datetime import UTC, date, datetime, timedelta
from pathlib import Path
from unittest import mock
from zoneinfo import ZoneInfo

from rust_golden import dump
from rust_golden_cards import _app_cfg, _Chat, _load

from jobpipe.adapters.storage.db import open_db
from jobpipe.clock import FakeClock, iso
from jobpipe.config.settings import ProtectedCfg
from jobpipe.domain.errors import InvalidTransition, StaleState
from jobpipe.services import control, live, protected
from jobpipe.services.events import transition

REPO = Path(__file__).resolve().parents[1]
OUT = REPO / "tests" / "fixtures" / "rust_golden_live.json"
SEED = 20261223
NOW = datetime(2026, 11, 26, 6, 0, tzinfo=UTC)
COMPANIES = ["Acme", "ACME Inc.", "Orbita AI", "Orbita", "Globex GmbH", "Ромашка", "Hooli Labs", "Beta Corp", "", None,
             " Delta  Trading ", "Linkedin", "Omega Group", "Initech, LLC"]
ADDRS = ["anna@orbita.ai", "hr@mail.globex.com", "HR@Acme.example", "x@beta.co.uk", "hit-reply@linkedin.com",
         "noreply@us.greenhouse-mail.io", "jobs@greenhouse.io", "hooli@hooli.tech", "a@omega.io", "bad address", "",
         None, "a@b", "who@abc.com", "r@notgreenhouse.io", "hh:Омега", "ann@initech.com"]
APP_STATES = ["draft", "ready", "awaiting_approval", "applied", "replied", "screening", "interview", "offer",
              "rejected", "withdrawn", "filling"]
JOB_STATES = ["shortlisted", "shortlisted", "labeled", "dropped", "closed"]
CATEGORIES = ["invite", "invite", "invite", "screening_question", "info_request", "rejection", None]
TABLES = {
    "jobs": "SELECT id, protected FROM jobs ORDER BY rowid",
    "applications": "SELECT id, state, updated_at FROM applications ORDER BY rowid",
    "events": "SELECT ts, entity, entity_id, kind, from_state, to_state, actor, data_json FROM events ORDER BY id",
    "control": "SELECT key, value, updated_at FROM control ORDER BY key",
}


def _ago(rng: random.Random, days: int) -> str:
    return iso(NOW - timedelta(minutes=rng.randrange(days * 1440)))


def _start(rng: random.Random) -> dict:
    pick = rng.choice
    jobs, apps, convs, messages = [], [], [], []
    for n in range(rng.randrange(2, 9)):
        company = pick(COMPANIES)
        jobs.append({"id": f"greenhouse:t{n}:{n}", "source": "greenhouse", "state": pick(JOB_STATES),
                     "company": company, "title": "Engineer", "url": f"https://jobs.example.com/{n}",
                     "protected": int(rng.random() < 0.1), "data_json": {}, "created_at": iso(NOW),
                     "updated_at": iso(NOW)})
        if rng.random() < 0.75:
            data = {"auto_approved": pick([True, True, False])} if rng.random() < 0.9 else {}
            apps.append({"id": f"app:{n}", "job_id": jobs[-1]["id"], "state": pick(APP_STATES), "data_json": data,
                         "idempotency_key": f"apply:{n}", "created_at": iso(NOW - timedelta(days=90)),
                         "updated_at": _ago(rng, 80)})
    for n in range(rng.randrange(0, 14)):
        draft = {"category": pick(CATEGORIES), "web_only": pick([True, False])}
        data = {"counterpart": pick(ADDRS), "name": pick(["Ann W", "", " ", "hh", "Борис"]),
                "subject": pick(["Interview  with\nus", "", "Слоты " * 20, "Вам написали", None])}
        if rng.random() < 0.9:
            data["draft"] = draft
        if rng.random() < 0.1:
            data = {}
        app = pick(apps)["id"] if apps and rng.random() < 0.3 else None
        convs.append({"id": f"conv:{n}", "channel": "gmail", "application_id": app,
                      "state": pick(["draft_ready", "draft_ready", "waiting", "triaged"]), "data_json": data,
                      "created_at": iso(NOW), "updated_at": iso(NOW)})
        for k in range(rng.randrange(1, 4)):
            ts = _ago(rng, pick([1, 10, 20, 80]))
            ts = pick([ts, ts, ts, ts[:19] + "Z", ts[:19] + "+00:00", ts[:19], ts[:10] + "?"])
            messages.append({"id": f"m{n}.{k}", "conversation_id": f"conv:{n}", "channel": "gmail",
                             "direction": pick(["in", "in", "in", "out"]), "ext_id": f"e{n}.{k}",
                             "from_addr": pick(ADDRS), "ts": ts, "body": "", "created_at": ts,
                             "category": pick(CATEGORIES)})
    entries = []
    for name in rng.sample([c for c in COMPANIES if c], rng.randrange(0, 4)):
        entries.append({"name": name, "reason": pick(["manual", "active_process"]),
                        "until": pick([None, "2026-11-25", "2026-11-26", "2027-01-01"]),
                        "aliases": pick([[], ["Beta Corp"], ["Omega"]]), "domains": pick([[], ["jobs.example.com"]])
                        if rng.random() < 0.05 else []})
    db = {"jobs": jobs, "applications": apps, "conversations": convs, "messages": messages}
    return {"tz": pick(["Asia/Almaty", "UTC", "America/New_York"]), "protected": entries,
            "db": {k: v for k, v in db.items() if v}}


def _calls(rng: random.Random, start: dict) -> list[list]:
    pick = rng.choice
    out: list[list] = []
    apps = start["db"].get("applications", [])
    for _ in range(rng.randrange(4, 12)):
        call = pick([["protect"], ["protect"], ["remind"], ["remind"], ["unprotect", pick([c for c in COMPANIES if c])],
                     ["advance", pick([60, 3600, 6 * 3600, 11 * 3600, 86400, 30 * 86400])],
                     ["flag", "paused", pick(["0", "0", "1"])],
                     ["move", pick(apps)["id"], pick(["replied", "screening", "interview"])] if apps else ["remind"]])
        out.append(call)
    return out


def _answer(call: list, conn, clock: FakeClock, cfg, chat: _Chat):
    kind, args = call[0], call[1:]
    if kind == "protect":
        return live.protect_live(conn, clock, cfg, chat)
    if kind == "remind":
        return live.remind_replies(conn, clock, cfg, chat)
    if kind == "unprotect":
        class Today(date):                      # Python asks the computer's date here, Rust the clock
            @classmethod
            def today(cls):
                return clock.now().astimezone(ZoneInfo(cfg.settings.timezone)).date()

        with mock.patch.object(protected, "date", Today):
            return bool(protected.unprotect(cfg.paths.config_dir / "protected.yaml", conn, clock, args[0]))
    if kind == "advance":
        return clock.advance(args[0])
    if kind == "flag":
        return control.set_flag(conn, clock, *args)
    if kind == "move":
        return bool(transition(conn, clock, "application", args[0], args[1])) and None
    raise AssertionError(kind)


ENDS = {InvalidTransition: "InvalidTransition", StaleState: "StaleState"}


def _case(rng: random.Random) -> dict:
    start = _start(rng)
    calls, answers = _calls(rng, start), []
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        home, clock = Path(tmp), FakeClock(NOW)
        (home / "config").mkdir()
        file = home / "config" / "protected.yaml"
        protected.save_file(file, ProtectedCfg(companies=start["protected"]))
        cfg = _app_cfg({"timezone": start["tz"], "policy": {}, "label": {}, "filters": {}}, home)
        conn, chat = open_db(home / "t.db", clock), _Chat()
        try:
            conn.execute("PRAGMA foreign_keys = OFF")
            _load(conn, start["db"])
            for call in calls:
                clock.advance(1)
                chat.sent.clear()
                try:
                    got = _answer(call, conn, clock, cfg, chat)
                except tuple(ENDS) as e:
                    got = {"error": ENDS[type(e)]}
                answers.append(json.loads(json.dumps([got, *chat.sent])))
            left = {t: [[json.loads(v) if isinstance(v, str) and v[:1] == "{" else v for v in r]
                        for r in conn.execute(sql)] for t, sql in TABLES.items()}
        finally:
            conn.close()
        companies = [[e.name, e.aliases, e.domains, e.reason, e.until] for e in protected.load_file(file).companies]
    return {**start, "calls": calls, "answers": answers, "left": left, "companies": companies}


def build(cases: int = 60) -> dict:
    rng = random.Random(SEED)
    return {"cases": [_case(rng) for _ in range(cases)]}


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
