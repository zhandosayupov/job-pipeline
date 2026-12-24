"""Golden answers for the state machine of applying (ADR 0049): random walks through services/apply.py.

    uv run python tools/rust_golden_apply.py            # rewrite tests/fixtures/rust_golden_apply.json
    uv run python tools/rust_golden_apply.py --cases 5000 --out /tmp/big.json    # a larger run, not for the repo

A walk starts from a few applications and calls what the timers, the worker and the owner call. The next call is picked
by the state the last one left, so walks get deep; some calls come at the wrong moment on purpose (a late result, a
second tap). Each call is kept with its answer and the messages it sent, and at the end every table is compared. The
Rust side is `rust/crates/jobpipe-apply/tests/golden_apply.rs`. Every name and text is made up.
"""
from __future__ import annotations

import argparse
import json
import random
import shutil
import sqlite3
import sys
import tempfile
from datetime import UTC, datetime, timedelta
from pathlib import Path
from unittest import mock

from rust_golden import dump
from rust_golden_cards import _app_cfg, _Chat, _load

from jobpipe.adapters.storage.db import open_db
from jobpipe.clock import FakeClock, iso
from jobpipe.domain.errors import InvalidTransition, Paused, StaleState
from jobpipe.services import apply, control, failures
from jobpipe.services import kb as kbmod
from jobpipe.services.forms import FormField
from jobpipe.services.llm_router import LLMUnavailable
from jobpipe.services.queue import Queue

REPO = Path(__file__).resolve().parents[1]
OUT = REPO / "tests" / "fixtures" / "rust_golden_apply.json"
SEED = 20261225
NOW = datetime(2026, 11, 26, 6, 0, tzinfo=UTC)

BASE = [
    {"key": "#first", "label": "First Name", "required": True},
    {"key": "#email", "label": "Email", "kind": "email", "required": True},
    {"key": "#cv", "label": "Resume/CV", "kind": "file", "required": True},
    {"key": "#letter", "label": "Cover Letter", "kind": "textarea"},
    {"key": "#spons", "label": "Will you now or in the future require sponsorship for employment visa status?",
     "kind": "select", "required": True, "options": ["Yes", "No"]},
]
EXTRA = [
    {"key": "#pay", "label": "What are your salary expectations?", "required": True},
    {"key": "#pet", "label": "What is the name of your first pet at Acme?", "required": True},
    {"key": "#notice", "label": "What is your notice period?", "required": True},
    {"key": "#home", "label": "Please complete this assignment: a take-home exercise", "kind": "textarea",
     "required": True},
    {"key": "#why", "label": "Почему вы хотите работать именно у нас, " + "очень " * 18 + "подробно?",
     "required": True},
    {"key": "#colour", "label": "Favourite colour", "kind": "select", "options": ["Red", "Blue"],
     "required": True},
    {"key": "#hear", "label": "How did you hear about us?"},
    {"key": "#ref", "label": "Please list your references"},
    {"key": "#pass", "label": "Upload your passport", "kind": "file", "required": True},
]
FORMS = [BASE, BASE[:2], [*BASE, EXTRA[2], EXTRA[6]], [*BASE, EXTRA[0]], [*BASE, EXTRA[1]],
         [*BASE, EXTRA[3], EXTRA[7]], [*BASE, EXTRA[4], EXTRA[1], EXTRA[5]], [*BASE, *EXTRA], [EXTRA[8]], []]

ERRORS = ["captcha or bot check", "sign in needed on www.wall.example.com", "sign in needed",
          "the site refuses us (HTTP 403)", "TimeoutError: Page.goto: Timeout 30000ms exceeded.",
          "the browser was closed during the task", "company application limit",
          "required fields still empty after filling: Pet", "no form fields found",
          "ошибка " * 45, "", None]
HN = "https://news.ycombinator.com/item?id={n}"
JOBS = [
    ("greenhouse", "https://boards.greenhouse.io/acme/jobs/{n}", {}),
    ("greenhouse", "https://careers.acme.example/jobs?gh_jid={n}", {}),
    ("lever", "https://jobs.lever.co/acme/{n}", {}),
    ("hh", "https://hh.kz/vacancy/{n}", {}),
    ("wwr", "https://www.jobs.example.com/{n}", {}),
    ("wwr", "https://www.jobs.example.com/{n}", {}),
    ("telegram", "https://t.me/jobs/{n}", {"extra": {"links": []}}),
    ("telegram", "https://t.me/jobs/{n}", {"extra": None}),
    ("hn", HN, {"extra": {"apply_email": "jobs@acme.example", "email_plain": True}}),
    ("hn", HN, {"extra": {"apply_email": "hi@acme.example"}}),
    ("hn", HN, {"extra": {"apply_email": ""}}),
]
PLATFORMS = ["greenhouse", "lever", "hh", "generic", "email"]
KINDS = [*apply.CAPTCHA_NAMES, "unknown", None]
TABLES = {
    "jobs": "SELECT id, state, updated_at FROM jobs ORDER BY rowid",
    "applications": "SELECT id, state, data_json, updated_at FROM applications ORDER BY rowid",
    "events": "SELECT ts, entity, entity_id, kind, from_state, to_state, actor, data_json FROM events ORDER BY id",
    "tasks": "SELECT id, type, payload_json, status, attempts, max_attempts, next_run_at, idempotency_key, last_error, "
             "lease_owner, lease_until, updated_at FROM tasks ORDER BY id",
    "side_effects": "SELECT key, kind, status, data_json, created_at, updated_at FROM side_effects ORDER BY key",
    "control": "SELECT key, value, updated_at FROM control ORDER BY key",
    "questions": "SELECT id, pattern, label, kind, options_json, app_ids_json, state, answer, created_at "
                 "FROM questions ORDER BY id",
}


class _NoCache(dict):
    """`_SENT_CACHE` misses a change within one moment of a fake clock; Rust has no such cache."""

    def update(self, *_args, **_kwargs) -> None:
        pass


class _NoLLM:
    def complete(self, *_args, **_kwargs):
        raise LLMUnavailable("form_answer_batch", ["no provider"])


def _start(rng: random.Random) -> dict:
    """A config and a few applications."""
    pick = rng.choice
    jobs, apps, events = [], [], []
    for n in range(1, rng.randrange(2, 6)):
        source, url, data = pick(JOBS)
        company = pick(["Acme", "ACME", "Globex", "Ромашка", "РОМАШКА", "Hooli"])
        job = {"id": f"{source}:acme:{n}", "source": source, "state": pick(["shortlisted"] * 4 + ["closed"]),
               "protected": int(rng.random() < 0.1), "company": company, "title": pick(["C++ Engineer", "Инженер C++"]),
               "url": url.format(n=n), "country": pick(["NL", "KZ", "US", None]),
               "data_json": data | {"lang": pick(["en", "ru"]), "label": {"score": rng.randrange(40, 99)}}
               | ({"salary": "$150,000 - $190,000"} if rng.random() < 0.4 else {}),
               "created_at": iso(NOW), "updated_at": iso(NOW)}
        files = (("pdf", "cv.pdf", 0.95), ("letter", "letter.txt", 0.6), ("tex", "cv.tex", 1))
        kept = {"approved_cv": rng.random() < 0.93,
                "artifacts": {k: f"@home/{v}" for k, v, share in files if rng.random() < share}}
        for key, share, value in (("manual", 0.06, True), ("blocked", 0.05, ["a number the KB does not have"]),
                                  ("captcha_retries", 0.3, rng.randrange(4)), ("login_retries", 0.3, rng.randrange(5)),
                                  ("requeues", 0.4, rng.randrange(3)), ("unknown_key", 0.1, {"kept": [1, None]}),
                                  ("changed_refills", 0.2, 1)):
            if rng.random() < share:
                kept[key] = value
        app = f"app:{n}"
        state = pick(["ready"] * 9 + ["applied", "withdrawn", "filling", "submitting"])
        if state in ("applied", "submitting"):
            events.append({"ts": iso(NOW - timedelta(days=rng.randrange(1, 9))), "entity": "application",
                           "entity_id": app, "kind": "transition", "to_state": "submitting", "actor": "apply"})
        jobs.append(job)
        apps.append({"id": app, "job_id": job["id"], "state": state, "idempotency_key": f"apply:{n}",
                     "data_json": kept, "created_at": iso(NOW - timedelta(hours=n)),
                     "updated_at": iso(NOW - timedelta(minutes=7 * n % 5))})
    flags = [{"key": f"dry_run.{p}", "value": "0", "updated_at": iso(NOW)} for p in PLATFORMS if rng.random() < 0.9]
    policy = {
        "autonomy": {"apply": pick(["L2", "L2", "L2", "L1"])}, "approval_cards": rng.random() < 0.6,
        "interrupted_submits": pick(["ask", "retry"]), "similar_roles": pick(["ask", "allow", "allow"]),
        "pause_site_after_failures": pick([None, 1, 2, 5]), "require_cv_approval": rng.random() < 0.7,
        "daily_caps": pick([{}, {}, {}, {"greenhouse": 1, "generic": 1}]),
        "company_caps": pick([{}, {"default": {"max": 2, "days": 30}}, {"acme": {"max": 1, "days": 3}}]),
        "visa_when_country_unknown": pick(["ask", "needs_sponsorship"]),
        "apply_platforms": pick([PLATFORMS, PLATFORMS, ["greenhouse", "hh"]]),
    }
    db = {"jobs": jobs, "applications": apps, "events": events, "control": flags}
    return {"cfg": {"timezone": pick(["Asia/Almaty", "UTC", "America/New_York"]), "policy": policy},
            "db": {k: v for k, v in db.items() if v}}


def _trouble(rng: random.Random) -> dict:
    """What a fill or a submit reports when it did not go through."""
    pick = rng.choice
    out = {"error": pick(ERRORS)}
    kind = pick(["captcha", "captcha", "gone", "login", "blocked", "infra", None, None])
    if kind:
        out[kind] = True
    if kind == "captcha" or rng.random() < 0.05:
        out["captcha_kind"] = pick(KINDS)
    return out


def _result(rng: random.Random, kind: str) -> dict:
    out = _trouble(rng) if rng.random() < 0.45 else {}
    if kind == "fill":
        out = {"ok": not out} | out
    elif not out:
        out = rng.choice([{"clicked": True, "confirmed": True}, {"clicked": True, "confirmed": True}, {"clicked": True},
                          {"clicked": True, "error": "TargetClosed"}, {"changed": True}])
        if "changed" in out and rng.random() < 0.85:
            out["new_fields"] = rng.randrange(len(FORMS))
        if rng.random() < 0.1:
            out["captcha_kind"] = rng.choice(KINDS)
    if rng.random() < 0.3:
        out["screenshot"] = rng.choice(["@home/cv.pdf", "/shots/gone.png"])
    return out


def _next(rng: random.Random, conn: sqlite3.Connection) -> list[list]:
    """The next calls, most of them fitting the state of a random application."""
    pick = rng.choice
    if rng.random() < 0.25:
        return [pick([["schedule", pick([1, 20])], ["heal"], ["card", pick(["", "было"])], ["refill"], ["answers"],
                      ["requeue", rng.random() < 0.6], ["stuck", pick([None, 0, 1, 2]), rng.random() < 0.5],
                      ["flag", pick(["paused", *(f"dry_run.{p}" for p in PLATFORMS)]), pick(["0", "0", "1"])],
                      ["advance", pick([1, 60, 1900, 4000, 22000, 45000, 90000])], ["flag", "paused", "0"]])]
    apps = [tuple(r) for r in conn.execute("SELECT rowid, id, state FROM applications ORDER BY rowid")]
    moving = [a for a in apps if a[2] not in ("ready", "applied", "withdrawn")]
    rowid, app, state = pick(moving if moving and rng.random() < 0.9 else apps)
    if rng.random() < 0.06:
        state = pick(["filling", "submitting", "awaiting_approval", "submit_unknown", "apply_failed"])
    done = rng.random() < 0.85
    if state == "filling":
        if rng.random() < 0.07:
            return [["broken", app, pick(ERRORS) or "", "filling"]]
        form = pick([0, 0, 1, 2, 2, rng.randrange(len(FORMS))])
        return [*([["finish", apply.FILL]] if done else []), ["resolve", app, form],
                ["fill", app, _result(rng, "fill")]]
    if state == "submitting":
        if rng.random() < 0.2:
            return [["lost", app]]
        return [*([["finish", apply.SUBMIT]] if done else []), ["submit", app, _result(rng, "submit")]]
    if state == "awaiting_approval":
        return [pick([["decide", pick(["ok", "ok", "dry", "no", "odd"]), rowid],
                      ["tap", pick(["ok", "ok", "no", "later"]), rowid], ["refill"], ["card", ""]])]
    if state in ("submit_unknown", "apply_failed"):
        return [pick([["tap", pick(["done", "fail", "later", "mdone", "mskip", "ok"]), rowid], ["requeue", True],
                      ["requeue", True], ["requeue", True], ["card", "было"],
                      ["resolve_key", f"apply:{rowid}", pick(["done", "failed", "reset"])]])]
    return [["advance", pick([60, 2000, 45000, 90000])], ["schedule", 20]]


def _answer(call: list, conn, clock: FakeClock, cfg, chat: _Chat, kb, home: Path):
    kind, args = call[0], call[1:]
    queue = Queue(conn, clock, cfg.settings.queue)
    if kind in ("fill", "submit"):
        app, r = args[0], dict(args[1])
        if r.get("screenshot"):
            r["screenshot"] = r["screenshot"].replace("@home", home.as_posix())
        if kind == "fill":
            route = apply.on_fill_result(conn, clock, cfg, queue, chat, app, apply.FillResult(**r))
            return route.value if route else None
        if "new_fields" in r:
            r["new_fields"] = FORMS[r["new_fields"]]
        return apply.on_submit_result(conn, clock, cfg, kb, chat, app, apply.SubmitResult(**r))
    if kind == "schedule":
        return apply.schedule(conn, clock, cfg, queue, chat, limit=args[0])
    if kind == "resolve":
        res = apply.resolve_for(conn, cfg, kb, args[0], [FormField(**f) for f in FORMS[args[1]]])
        return [res.manifest_hash(), [f.key for f in res.unanswered]]
    if kind == "heal":
        return [apply.heal_lost_fills(conn, clock), apply.heal_lost_submits(conn, clock, cfg, chat)]
    if kind == "card":
        return apply.pending_card(conn, args[0])
    if kind == "refill":
        return apply.refill_answerable(conn, clock, cfg, kb)
    if kind == "answers":
        out = apply.answer_questions(conn, clock, cfg, chat, _NoLLM(), kb)
        return [out["answered"], out["for_owner"], out["refilled"]]
    if kind == "requeue":
        return apply.requeue_failed(conn, clock, cfg, force=args[0])
    if kind == "stuck":
        return failures.stuck_sites(conn, clock, *args)
    if kind == "flag":
        return control.set_flag(conn, clock, *args)
    if kind == "advance":
        return clock.advance(args[0])
    if kind == "broken":
        return apply.worker_broken(conn, clock, chat, *args)
    if kind == "finish":
        task = queue.lease("w", [args[0]])
        return task and [task.id, queue.complete(task.id)]
    if kind == "lost":
        return apply.submit_lost(conn, clock, chat, args[0], cfg=cfg)
    if kind == "decide":
        return apply.owner_decision(conn, clock, queue, *args)
    if kind == "tap":
        return apply.pending_action(conn, clock, queue, *args)
    if kind == "resolve_key":
        return control.SideEffects(conn, clock).resolve(*args)
    raise AssertionError(kind)


ENDS = {InvalidTransition: "InvalidTransition", StaleState: "StaleState", Paused: "Paused", KeyError: "NotFound"}


def _rows(conn: sqlite3.Connection) -> dict[str, list]:
    def cell(v):
        return json.loads(v) if isinstance(v, str) and v[:1] in "{[" and v else v

    return {t: [[cell(v) for v in r] for r in conn.execute(sql)] for t, sql in TABLES.items()}


def _walk(rng: random.Random, steps: int) -> dict:
    start = _start(rng)
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        home, clock = Path(tmp), FakeClock(NOW)
        shutil.copytree(REPO / "config.example" / "kb", home / "kb")
        (home / "cv.pdf").write_bytes(b"%PDF")
        (home / "letter.txt").write_bytes("Hello,\r\nбуду рад\n".encode())
        cfg = _app_cfg(start["cfg"] | {"label": {}, "filters": {}}, home)
        kb = kbmod.load(home / "kb")
        conn = open_db(home / "t.db", clock)
        chat, calls, answers = _Chat(), [], []
        try:
            _load(conn, json.loads(json.dumps(start["db"]).replace("@home", home.as_posix())))
            with mock.patch.object(apply, "_SENT_CACHE", _NoCache(at=None, db=None, rows=[])):
                while len(calls) < steps:
                    for call in _next(rng, conn):
                        clock.advance(1)
                        chat.sent.clear()
                        try:
                            got = _answer(call, conn, clock, cfg, chat, kb, home)
                        except tuple(ENDS) as e:
                            got = {"error": ENDS[type(e)]}
                        calls.append(call)
                        answers.append([got, *chat.sent])
                        answers[-1] = json.loads(json.dumps(answers[-1]))
            left = _rows(conn)
        finally:
            conn.close()
        out = json.dumps({**start, "calls": calls, "answers": answers, "left": left})
        return json.loads(out.replace(home.as_posix(), "@home"))


def build(cases: int = 250) -> dict:
    rng = random.Random(SEED)
    return {"forms": FORMS, "walks": [_walk(rng, rng.randrange(12, 45)) for _ in range(max(1, cases // 10))]}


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
