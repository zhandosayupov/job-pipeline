"""Golden answers of the worker API (ADR 0049): the same HTTP requests to api/worker.py and to the Rust server.

    uv run python tools/rust_golden_worker_api.py            # rewrite tests/fixtures/rust_golden_worker_api.json
    uv run python tools/rust_golden_worker_api.py --cases 5000 --out /tmp/big.json    # a larger run, not for the repo

A walk starts from a few applications and conversations and plays the laptop: it leases tasks and reports what came of
them, fitting or late or twice, sends heartbeats, asks for codes, posts messages, and now and then sends nonsense. In
between the owner taps, time passes and tasks are queued. Each call is kept with its status, its answer and the messages
it sent; at the end every table and the stored pictures are compared. The Rust side is
`rust/crates/jobpipe-bot/tests/golden_worker_api.rs`. Every name and text is made up.
"""
from __future__ import annotations

import argparse
import asyncio
import json
import logging
import random
import shutil
import sqlite3
import sys
import tempfile
import time
from datetime import timedelta
from email.utils import format_datetime
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

import aiohttp
from aiohttp import web
from aiohttp.test_utils import TestClient, TestServer
from rust_golden import dump
from rust_golden_apply import ENDS, FORMS, KINDS, NOW, _NoCache, _result, _start
from rust_golden_apply import TABLES as APPLY_TABLES
from rust_golden_cards import _app_cfg, _Chat, _load

from jobpipe.adapters.storage.db import open_db
from jobpipe.api import worker as api
from jobpipe.clock import FakeClock, iso
from jobpipe.config.settings import Secrets
from jobpipe.services import apply, control
from jobpipe.services import kb as kbmod
from jobpipe.services.queue import Queue

REPO = Path(__file__).resolve().parents[1]
OUT = REPO / "tests" / "fixtures" / "rust_golden_worker_api.json"
SEED = 20261227
TOKEN = "made-up-token"
TABLES = APPLY_TABLES | {
    "jobs": "SELECT id, state, source, company, title, url, location, country, posted_at, drop_rule, duplicate_of, "
            "last_seen, updated_at FROM jobs ORDER BY rowid",
    "workers": "SELECT id, last_seen, info_json FROM workers ORDER BY id",
    "conversations": "SELECT id, application_id, channel, state, data_json, created_at, updated_at "
                     "FROM conversations ORDER BY rowid",
    "messages": "SELECT id, conversation_id, channel, direction, ext_id, thread_key, from_addr, from_name, subject, "
                "ts, category, body, data_json, created_at, processed_at FROM messages ORDER BY rowid",
    "source_runs": "SELECT source, started_at, finished_at, status, fetched, new, kept, dropped, closed, error "
                   "FROM source_runs ORDER BY id",
}

MOMENTS = [
    "2026-12-01T13:32:00.000000Z", "2026-12-01T13:32:00Z", "2026-12-01T13:32:00.000001+00:00",
    "2026-12-01T13:32:00+00:00", "2026-12-01T18:32:00+05:00", "2026-12-01T13:32:00.123", "2026-12-01T13:32:00",
    "2026-12-01 13:32:00", "2026-12-01T13:32", "2026-12-01", "2026-12-01T13:32:00-03:30", "20261201T133200Z",
    "not a time", "", "None", "2026-13-01T00:00:00Z", "2026-12-01T25:00:00Z", "1764595920",
    "Tue, 01 Dec 2026 13:32:00 +0000",
]
JOB = "https://boards.greenhouse.io/acme/jobs/{}"
STATES = ["filling the form", "waiting for the owner to solve a captcha", "waiting for the e-mailed code (x)",
          "waiting for the owner to type the e-mailed code", None, 7,
          "waiting for the owner to solve a captcha (hcaptcha, after the click)"]
SUBJECTS = ["Security code for your application to Acme", "Your verification code", "Код подтверждения"]
BODIES = ["Copy and paste this code into the security code field: {}. It expires in 10 minutes.",
          "Your security code is {}.", "Код подтверждения: {}", "The code is valid for 24 hours.",
          "We saved your profile for you."]
SAYINGS = ["Hi! We have a C++ role at Acme. What is your notice period?", "Здравствуйте! Сколько лет опыта на C++?",
           "Спасибо, 🙂 до связи", "word " * 1210, "", None]
HH_PAGE = '<template id="HH-Lux-InitialState">{}</template>'


def _vacancies(rng: random.Random) -> str:
    items = [{"vacancyId": 100 + n, "name": rng.choice(["C++ Developer", "Java Developer", "Инженер C++"]),
              "company": {"visibleName": rng.choice(["Acme", "Ромашка", "Beta"])}, "area": {"name": "Алматы"},
              "snippet": {"req": "Low latency C++."}, "publicationTime": {"$": "2026-11-25T10:00:00+05:00"},
              "links": {"desktop": f"https://hh.kz/vacancy/{100 + n}?query=c"}}
             for n in rng.sample(range(6), rng.randrange(1, 4))]
    state = json.dumps({"vacancySearchResult": {"vacancies": items}}, ensure_ascii=False)
    return HH_PAGE.format(state.replace('"', "&quot;"))


def _conversations(rng: random.Random) -> list[dict]:
    out = []
    for n in range(1, 4):
        draft = {"text": f"Two weeks after signing the offer. №{n}", "reply_to": {"thread_key": str(4240 + n)}}
        if rng.random() < 0.15:
            draft = rng.choice([None, {"text": "no chat"}, {"reply_to": {}}, draft | {"reply_to": {}}])
        out.append({"id": f"conv:{n}", "state": "approved", "channel": "telegram", "created_at": iso(NOW),
                    "updated_at": iso(NOW), "data_json": {"draft": draft} if draft else {"subject": ""}})
    return out


def post(path: str, body: dict) -> list:
    return ["http", "POST", path, {"json": body}]


def get(path: str, **query) -> list:
    return ["http", "GET", path + "?" + "&".join(f"{k}={v}" for k, v in query.items()), None]


def _heartbeat(rng: random.Random, clock: FakeClock) -> list:
    pick = rng.choice
    info: dict = {"ready": True, "версия": 1.5}
    if rng.random() < 0.7:
        info |= {"captcha": JOB.format(rng.randrange(1, 4)), "state": pick(STATES)}
        if rng.random() < 0.5:
            info["captcha_kind"] = pick([k for k in KINDS])
        if rng.random() < 0.6:
            clicked = clock.now() - timedelta(seconds=rng.choice([0, 1, 40]), microseconds=5)
            info["code_since"] = pick([clicked.isoformat(), iso(clicked), "soon", "", None])
    return post("/worker/heartbeat", {"worker": pick(["laptop", "laptop", "userbot", "w" * 80]), "info": info})


def _message(rng: random.Random) -> dict:
    pick = rng.choice
    raw = {"chat_id": pick([4241, 4242, "777", 9]), "msg_id": rng.randrange(6), "out": pick([False, False, True]),
           "text": pick(SAYINGS)}
    for key, values in (("ts", ["2026-11-26T09:00:00Z", None]), ("from_id", [4242]), ("username", ["olga_hr", None]),
                        ("from_name", ["Olga", "Диана " * 30, None]), ("company", ["Acme", "Ромашка " * 15]),
                        ("channel", ["hh", "hh", "telegram"])):
        if rng.random() < 0.6:
            raw[key] = pick(values)
    if rng.random() < 0.02:
        del raw[pick(["chat_id", "msg_id"])]
    return raw


def _mail(rng: random.Random, clock: FakeClock) -> list:
    if rng.random() < 0.15:
        return ["mail", rng.choice([None, "broken"])]
    raws = []
    for _ in range(rng.randrange(1, 4)):
        at = clock.now() - timedelta(seconds=rng.choice([-20, 0, 10, 29, 31, 200]))
        date = f"Date: {format_datetime(at)}\n" if rng.random() < 0.93 else ""
        code = rng.choice(["5652 9053", "X7k29QpA", "48 21 07", "11112222"])
        raws.append(f"From: Greenhouse <noreply@greenhouse.example>\nSubject: {rng.choice(SUBJECTS[:2])}\n{date}"
                    f"Content-Type: text/plain; charset=utf-8\n\n{rng.choice(BODIES).format(code)}\n")
    return ["mail", raws]


def _report(rng: random.Random, task: dict) -> list[list]:
    """What the worker posts about a leased task, with the scan of its form before it."""
    pick, kind = rng.choice, task["type"]
    before, extra = [], {}
    if kind == apply.FILL:
        name, result = "fill", _result(rng, "fill")
        if rng.random() < 0.9:
            form = pick([0, 0, 0, 1, 2, rng.randrange(len(FORMS))])
            before = [post("/worker/resolve", {"app_id": task["app_id"], "fields": form})]
        if rng.random() < 0.7:
            extra = {"inline": True, "worker": pick(["laptop", "", "w" * 80])}
    elif kind == apply.SUBMIT:
        name, result = "submit", _result(rng, "submit")
    elif kind == api.WEB_SCAN:
        page = pick([{"html": _vacancies(rng)}, {"html": _vacancies(rng)}, {"error": "captcha: not a person"},
                     {"error": "TimeoutError"}, {"html": "<p>nothing</p>"}])
        name = "scan"
        result = {"source": pick(["hh", "hh", "hh", "other"]), "pages": [{"url": "https://hh.kz/s"} | page]}
        if rng.random() < 0.1:
            result = {"source": "hh"}
    elif kind == api.HH_CHATS:
        name, result = "chats", {"chats": rng.randrange(3), "messages": [_message(rng) | {"channel": "hh"}
                                                                        for _ in range(rng.randrange(3))]}
    elif kind == api.HH_RAISE:
        name, result = "raise", {"key": task["key"], "raised": pick([0, 2, None])}
        if rng.random() < 0.3:
            result["captcha"] = True
    else:
        name, result = "tg_draft", pick([{"key": task["key"], "ok": True}, {"key": task["key"], "ok": True},
                                         {"key": task["key"], "ok": False, "error": "FloodWaitError"},
                                         {"key": task["key"], "ok": False}])
    if name in ("chats", "raise") and rng.random() < 0.5:
        result["error"] = pick(["sign in to hh needed", "", None, "ошибка " * 40])
    payload = {"task_id": pick([task["task_id"]] * 5 + [str(task["task_id"])]), "kind": name,
               "app_id": task.get("app_id", f"{name}:hh"), "result": result, **extra}
    parts = [["json", payload]]
    if rng.random() < 0.4:
        parts.insert(pick([1, 1, 1, 1, 0]), ["screenshot", "PNG" * rng.randrange(1, 9)])
    return [*before, ["http", "POST", "/worker/result", {"form": parts}]]


def _nonsense(rng: random.Random) -> list:
    return rng.choice([
        ["http", "POST", "/worker/heartbeat", {"json": {}}, "wrong"], ["http", "GET", "/worker/code", None, ""],
        post("/worker/heartbeat", {}), post("/worker/heartbeat", {"info": [1]}), ["http", "GET", "/worker/x", None],
        ["http", "POST", "/worker/inbound", {"raw": "not json"}], get("/worker/result", a=1),
        post("/worker/inbound", {"messages": None}), post("/worker/inbound", {"messages": [1]}),
        post("/worker/resolve", {"fields": 0}), post("/worker/resolve", {"app_id": "app:nobody", "fields": 0}),
        post("/worker/resolve", {"app_id": "app:1", "fields": [{"key": "#a", "label": "A", "kind": "odd"}]}),
        get("/worker/lease", wait="soon"), get("/worker/artifact/app:nobody/pdf", x=1),
        ["http", "POST", "/worker/result", {"form": [["screenshot", "PNG"]]}],
        ["http", "POST", "/worker/result", {"form": [["json", {"kind": "fill", "app_id": "../../up", "task_id": 1,
                                                               "result": {"ok": True}}], ["screenshot", "PNG"]]}],
        ["http", "POST", "/worker/result", {"form": [["json", {"kind": "submit", "app_id": "app:1", "task_id": "x",
                                                               "result": {}}]]}],
        ["http", "POST", "/worker/result", {"form": [["json", {"kind": "fill", "app_id": "app:1", "task_id": 1,
                                                               "result": {}}]]}],
    ])


def _next(rng: random.Random, conn: sqlite3.Connection, clock: FakeClock, seen: list[dict], n: int) -> list[list]:
    pick, chance = rng.choice, rng.random()
    if seen and chance < 0.4:
        task = seen[-1] if rng.random() < 0.8 else pick(seen)
        if rng.random() < 0.9:
            seen.remove(task)                                      # now and then reported again, or never
        return _report(rng, task)
    if chance < 0.62:
        due = [r[0] for r in conn.execute("SELECT type FROM tasks WHERE status = 'pending' AND next_run_at <= ?",
                                          (iso(clock.now()),)) if r[0] in api.WORKER_TYPES]
        if due or rng.random() < 0.05:
            types = pick(["", "", "", "", "x,scan.web", "x"] if set(due) - {"tg.draft"} else ["tg.draft"])
            platforms = pick(["", "", "", "", "", "greenhouse", "hh,lever"])
            return [get("/worker/lease", worker=pick(["laptop", "userbot"]), wait=0, types=types,
                        platforms=platforms)]
        waiting = [r[0] for r in conn.execute("SELECT rowid FROM applications WHERE state = 'awaiting_approval'")]
        if waiting and rng.random() < 0.6:
            return [["decide", "ok", pick(waiting)]]
        conv = f"conv:{rng.randrange(1, 5)}"
        return [pick([["raise", f"hh.raise:{n}"], ["enqueue", api.HH_CHATS, {"platform": "hh"}, f"chats:{n}"],
                      ["enqueue", api.WEB_SCAN, {"platform": "hh", "source": "hh", "urls": ["u"]}, f"scan:{n}"],
                      ["enqueue", "tg.draft", {"conv_id": conv, "key": f"draft:{conv}"}, f"tg:{n}"],
                      ["schedule", 20], ["advance", 45000]])]
    if chance < 0.70:
        prompt = pick(STATES[2:4])
        url, clicked = JOB.format(rng.randrange(1, 4)), (clock.now() + timedelta(seconds=1)).isoformat()
        info = {"captcha": url, "state": prompt, "code_since": clicked}
        again = [["advance", 6], get("/worker/code", a=1)] if rng.random() < 0.6 else []
        owner = [["flag", api.CODE_VALUE, "999111"]] if rng.random() < 0.2 else []
        return [post("/worker/heartbeat", {"worker": "laptop", "info": info}), _mail(rng, clock), *owner,
                get("/worker/code", a=1), *again, get("/worker/code", a=1)]
    if chance < 0.76:
        return [_heartbeat(rng, clock)]
    if chance < 0.80:
        return [post("/worker/inbound", {"messages": [_message(rng) for _ in range(rng.randrange(4))]})]
    if chance < 0.83:
        return [get(f"/worker/artifact/app:{rng.randrange(1, 4)}/{pick(['pdf', 'tex', 'letter', 'odd'])}", a=1)]
    if chance < 0.88:
        return [_nonsense(rng)]
    if chance < 0.91:
        return [["flag", "paused", "1"], get("/worker/lease", wait=0), *(_report(rng, seen.pop()) if seen else []),
                ["flag", "paused", "0"]]
    if chance < 0.95 and seen and rng.random() < 0.5:              # the laptop went to sleep: its tasks run out
        seen.clear()
        return [["advance", 700], get("/worker/lease", wait=0), get("/worker/lease", wait=0, types="tg.draft")]
    if chance < 0.93:
        return [["kb", False], *(_report(rng, seen.pop()) if seen else [_nonsense(rng)]), ["kb", True]]
    later = iso(clock.now() + timedelta(hours=1))
    return [pick([["advance", 700], ["advance", 700], ["advance", 700], ["advance", 45000], ["schedule", 20],
                  ["flag", api.VIEW_FLAG, pick(["1", "0"])], ["flag", "mute.until", later]])]


class _Box:
    def __init__(self, mails, chat: _Chat):
        self.mails, self.chat = mails, chat

    def __enter__(self):
        if self.mails == "broken":
            raise OSError("no connection")
        return self

    def __exit__(self, *_exc):
        return None

    def recent_by_subject(self, phrases, since, limit=10):
        self.chat.sent.append(["asked", list(phrases), since.isoformat(), limit])
        return [m.encode() for m in self.mails]


async def _request(client: TestClient, call: list) -> list:
    _, method, path, body, *token = call
    headers = {"Authorization": f"Bearer {token[0] if token else TOKEN}"}
    data = None
    if body and "form" in body:
        data = aiohttp.FormData()
        for name, value in body["form"]:
            if name == "json":
                value = json.loads(json.dumps(value))
                result = value["result"]
                if isinstance(result.get("new_fields"), int):
                    result["new_fields"] = FORMS[result["new_fields"]]
                data.add_field(name, json.dumps(value), content_type="application/json")
            else:
                data.add_field(name, value.encode(), filename="shot.png", content_type="image/png")
    elif body and "raw" in body:
        data = body["raw"]
    elif body:
        value = body["json"]
        if isinstance(value.get("fields"), int):
            value = value | {"fields": FORMS[value["fields"]]}
        data = json.dumps(value)
    async with client.request(method, path, data=data, headers=headers) as r:
        text = (await r.read()).decode()
        return [r.status, json.loads(text) if r.content_type == "application/json" else text]


def _here(call: list, conn, clock: FakeClock, cfg, chat: _Chat, box: dict, home: Path):
    kind, args = call[0], call[1:]
    queue = Queue(conn, clock, cfg.settings.queue)
    if kind == "advance":
        return clock.advance(args[0])
    if kind == "schedule":
        return apply.schedule(conn, clock, cfg, queue, chat, limit=args[0])
    if kind == "flag":
        return control.set_flag(conn, clock, *args)
    if kind == "decide":
        return apply.owner_decision(conn, clock, queue, *args)
    if kind == "enqueue":
        return queue.enqueue(args[0], args[1], idempotency_key=args[2])[0]
    if kind == "raise":
        planned = control.SideEffects(conn, clock).plan(args[0], "hh_raise", {"at": args[0]})
        return [planned, queue.enqueue(api.HH_RAISE, {"platform": "hh", "key": args[0]}, idempotency_key=args[0])[0]]
    if kind == "mail":
        box["mails"] = args[0]
        return None
    if kind == "kb":
        old, new = ("off", "kb") if args[0] else ("kb", "off")
        if (home / old).exists():
            (home / old).rename(home / new)
        return None
    raise AssertionError(kind)


def _rows(conn: sqlite3.Connection) -> dict[str, list]:
    def cell(v):
        return json.loads(v) if isinstance(v, str) and v[:1] in ("{", "[") else v

    return {t: [[cell(v) for v in r] for r in conn.execute(sql)] for t, sql in TABLES.items()}


async def _walk(rng: random.Random, steps: int) -> dict:
    start = _start(rng)
    if rng.random() < 0.8:                                         # mostly a policy that lets a filled form go out
        start["cfg"]["policy"] |= {"autonomy": {"apply": "L2"}, "similar_roles": "allow", "daily_caps": {},
                                   "company_caps": {}, "visa_when_country_unknown": "needs_sponsorship",
                                   "pause_site_after_failures": None}
    start["db"]["conversations"] = _conversations(rng)
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        home, clock = Path(tmp), FakeClock(NOW)
        shutil.copytree(REPO / "config.example" / "kb", home / "kb")
        (home / "cv.pdf").write_bytes(b"%PDF")
        (home / "letter.txt").write_bytes("Hello,\r\nбуду рад\n".encode())
        cfg = _app_cfg(start["cfg"] | {"label": {}, "filters": {}}, home)
        cfg.secrets = Secrets({"WORKER_TOKEN": TOKEN})
        conn = open_db(home / "t.db", clock)
        chat, box, calls, answers = _Chat(), {"mails": None}, [], []
        seen: list[dict] = []

        def kb():
            return kbmod.load(home / "kb") if (home / "kb").exists() else None

        def factory(_cfg, _kb):
            return None if box["mails"] is None else lambda: _Box(box["mails"], chat)

        app = web.Application(client_max_size=20 * 1024 * 1024)
        app.add_routes(api.WorkerAPI(cfg, clock, notifier=chat, kb_loader=kb).routes())
        wall = SimpleNamespace(time=lambda: clock.now().timestamp(), monotonic=time.monotonic)
        try:
            _load(conn, json.loads(json.dumps(start["db"]).replace("@home", home.as_posix())))
            with (mock.patch.object(apply, "_SENT_CACHE", _NoCache(at=None, db=None, rows=[])),
                  mock.patch.object(api, "time", wall),
                  mock.patch("jobpipe.services.inbox.mailbox_factory", factory)):
                async with TestClient(TestServer(app)) as client:
                    todo = [["schedule", 20]]
                    while len(calls) < steps:
                        for call in todo:
                            clock.advance(1)
                            chat.sent.clear()
                            try:
                                got = (await _request(client, call) if call[0] == "http"
                                       else _here(call, conn, clock, cfg, chat, box, home))
                            except tuple(ENDS) as e:
                                got = {"error": ENDS[type(e)]}
                            calls.append(call)
                            answers.append(json.loads(json.dumps([got, *chat.sent])))
                            if call[0] == "http" and got[0] == 200 and isinstance(got[1], dict):
                                seen += [t for t in (got[1].get("task"), got[1].get("submit")) if t]
                        todo = _next(rng, conn, clock, seen, len(calls))
            left = _rows(conn)
            left["files"] = [[p.relative_to(home).as_posix(), p.stat().st_size]
                             for p in sorted((home / "artifacts").rglob("*.png"))]
        finally:
            conn.close()
        out = json.dumps({**start, "calls": calls, "answers": answers, "left": left})
        return json.loads(out.replace(home.as_posix(), "@home"))


async def _walks(rng: random.Random, n: int) -> list[dict]:
    return [await _walk(rng, rng.randrange(20, 60)) for _ in range(n)]


def build(cases: int = 250) -> dict:
    rng = random.Random(SEED)
    was = logging.root.manager.disable
    logging.disable(logging.CRITICAL)                   # the 500s are wanted
    try:
        walks = asyncio.run(_walks(rng, max(1, cases // 18)))
    finally:
        logging.disable(was)
    moments = [[m, iso(at) if (at := api._moment(m)) else None] for m in MOMENTS]
    return {"forms": FORMS, "moments": moments, "walks": walks}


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
