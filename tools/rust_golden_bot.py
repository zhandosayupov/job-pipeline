"""Golden answers of the Telegram bot (ADR 0049): what it sends to Telegram for the owner's commands, taps and texts.

    uv run python tools/rust_golden_bot.py            # rewrite tests/fixtures/rust_golden_bot.json
    uv run python tools/rust_golden_bot.py --cases 500 --out /tmp/big.json    # a larger run, not for the repo

A case is a small database, a config and a list of updates, given to the real aiogram dispatcher. For each update the
file holds the calls of the Bot API it made (or "error" at the end when the handler raised); at the end the tables.
The Rust side is `rust/crates/jobpipe-bot/tests/golden_bot.rs`. Every name and text is made up.
"""
from __future__ import annotations

import argparse
import asyncio
import json
import random
import re
import shutil
import sys
import tempfile
from datetime import date
from pathlib import Path
from unittest import mock
from zoneinfo import ZoneInfo

from aiogram import Bot
from aiogram.client.session.base import BaseSession
from aiogram.exceptions import TelegramBadRequest
from aiogram.types import BotFullInfo, Message, Update
from rust_golden import dump
from rust_golden_cards import NOW, _app_cfg, _config, _load, _Pick, _tables, _when
from rust_golden_gates import _calendar, _Day

import jobpipe.clock
from jobpipe.adapters.storage.db import open_db
from jobpipe.bot.app import BotService, build_dispatcher
from jobpipe.clock import FakeClock, iso
from jobpipe.config.settings import ProtectedCfg
from jobpipe.services import apply, cards
from jobpipe.services import protected as prot

REPO = Path(__file__).resolve().parents[1]
OUT = REPO / "tests" / "fixtures" / "rust_golden_bot.json"
KB = REPO / "config.example" / "kb"
SEED = 20261227
OWNER = 1
RATED = 0.4                                         # the card /rate picks
TABLES = {
    "jobs": "id, state, protected, data_json, updated_at", "applications": "id, state, data_json, updated_at",
    "conversations": "id, state, data_json, updated_at", "questions": "*",
    "messages": "id, conversation_id, channel, ext_id, from_addr, from_name, body, data_json, ts",
    "tasks": "type, status, payload_json, idempotency_key, next_run_at", "side_effects": "key, status",
    "events": "ts, entity, entity_id, kind, from_state, to_state, actor, data_json",
    "control": "key, value, updated_at", "held_messages": "text, n",
}

HOLES = ["[[ВПИШИ: зарплату]]", "[[ВПИШИ: дату начала]]", "[[ВПИШИ: время для звонка]]"]
PLAIN = ["Yes", "3 года", "123456", "AB-12 cd", "отмена", "/cancel", "Cancel", "  до 5000 EUR ", "/nonsense", "привет",
         "код 1234567890", "/start@other_bot", "/", "📌 текст", "1"]
COMMANDS = ["start", "help", "status", "failures", "view", "hide", "resume", "pause", "sources", "shortlist",
            "funnel", "rate", "questions", "pending", "protected", "todo", "inbox", "unmute"]
WITH_ARGS = {"mute": ["", "30m", "abc", "до 18:00", " 2h "],
             "protect": ["", "  ", "Acme", "Globex; Ромашка ;;", ";", "Initech\nHooli"],
             "unprotect": ["", "Acme", "Nobody", " Ромашка "],
             "dryrun": ["", "hh", "hh on", "hh  off x", "lever maybe"],
             "wa": ["", "+7 700 000 00 01\nHello, are you open to a call?", "Мария", "Мария\nКогда вам удобно?",
                    "\nтекст", "  +77000000001   Hi"]}
TAPS = {"p": ["ok", "no", "later", "mdone", "mskip", "done", "fail", "next", "dry", "odd", "shot"],
        "t": ["go", "draft", "skip", "later", "next", "odd"], "tp": ["go", "draft", "skip", "later", "next", "top"],
        "u": ["go", "draft", "skip", "later", "odd"], "c": ["ok", "no"], "d": ["r"],
        "j": ["go", "draft", "skip", "prot", "odd"], "a": ["ok", "redo", "cancel", "odd"],
        "s": ["ok", "no", "dry", "odd"], "m": ["ok", "redo", "fill", "save", "no", "odd"], "r": ["up", "down"]}
ODD = ["", "zzz:1:2", "p", "p:next", "t:go:x", "q:a", "q:m:1:x", "c:", "d:", "pp:next:1", "m:ok: 1 "]


def _talks(rng: random.Random, db: dict) -> None:
    """Conversations with drafts, and mail of every kind for /inbox."""
    pick = rng.choice
    apps = [a["id"] for a in db.get("applications", [])]
    db["conversations"], db["messages"] = [], []
    for i in range(rng.randrange(9)):
        holes = rng.sample(HOLES, rng.randrange(3))
        draft = {"n": rng.randrange(1, 4), "ok": rng.random() < 0.8, "web_only": rng.random() < 0.2,
                 "text": " / ".join(["Hello,", *holes, "Alex"]), "placeholders": holes,
                 "keep": {h: "What is your notice period?" for h in holes if rng.random() < 0.6},
                 "reply_to": {"addr": "jane@acme.example", "subject": "Re: x", "ext_id": "<1@x>", "references": ""}}
        if rng.random() < 0.3:
            draft["last_answer"] = {"question": "What is your notice period?", "answer": "Two weeks"}
        data = {"draft": draft, "subject": pick(["Interview with Acme", "", "Длинная тема " * 9])}
        for key, value in (("name", "Jane Recruiter"), ("counterpart", "jane@acme.example")):
            if rng.random() < 0.7:
                data[key] = value
        state = pick(["draft_ready"] * 5 + ["approved", "waiting", "waiting", "triaged", "new", "closed"])
        channel = pick(["gmail", "gmail", "whatsapp", "telegram"])
        when = iso(NOW) if rng.random() < 0.1 else _when(rng, pick([0.03, 1, 9]))
        db["conversations"].append({"id": f"c{i}", "application_id": pick([None, *apps]), "channel": channel,
                                    "state": state, "data_json": data, "created_at": when, "updated_at": when})
        for n in range(rng.randrange(3)):
            links = pick([[], ["https://acme.example/jobs/1"], ["https://x.example/Unsubscribe?u=1"]])
            sender = pick(["jane@acme.example", "digest@news.example", "messages@linkedin.com", None])
            db["messages"].append({"id": f"m{i}.{n}", "conversation_id": f"c{i}", "channel": channel, "direction": "in",
                                   "ext_id": f"{i}.{n}", "from_addr": sender, "ts": _when(rng), "category": pick([
                                       "invite", "info_request", "screening_question", "ack", "offer", None]),
                                   "data_json": {"links": links}, "created_at": when})
    for i in range(rng.randrange(3)):
        db["events"].append({"ts": _when(rng), "entity": "conversation", "entity_id": f"c{i}", "kind": "reply_outcome",
                             "to_state": None, "actor": "owner", "data_json": {"clean": rng.random() < 0.5}})


def _start(rng: random.Random) -> dict:
    pick = rng.choice
    db = _tables(rng)
    del db["runs"]                                  # /pause stops the processes of these rows
    _talks(rng, db)
    options = [[], ["Yes", "No"], ["LinkedIn", "Friend", "Other"]]
    labels = ["Why us?", "How did you hear about us?", "Готовы к переезду?"]
    db["questions"] = [{"pattern": f"^p{i}$", "label": pick(labels),
                        "kind": pick(["text", "radio", "combobox", "checkbox"]),
                        "options_json": json.dumps(pick(options)), "app_ids_json": "[]", "created_at": _when(rng),
                        "state": pick(["open"] * 3 + ["answered", "skipped"])} for i in range(rng.randrange(6))]
    for r in db["source_runs"]:
        r.update(fetched=rng.randrange(900), new=rng.randrange(40), kept=rng.randrange(9),
                 error=pick([None, None, json.dumps(["HTTP 403 " * 12, "x"]), json.dumps([""])]))
    flags = {"code.pending": pick(["", "https://example.com/1"]), "code.offered": pick(["", "987654"]),
             "code.since": pick([iso(NOW), _when(rng, 0.02)]), "code.value": ""}
    db["control"] += [{"key": k, "value": v, "updated_at": _when(rng)} for k, v in flags.items() if rng.random() < 0.5]
    return {"cfg": _config(rng), "db": {k: v for k, v in db.items() if v}}


def _steps(rng: random.Random, db: dict) -> list[dict]:
    pick = rng.choice
    size = {t: len(db.get(t, [])) + 1 for t in ("jobs", "applications", "conversations", "questions")}
    of = {"p": "applications", "a": "applications", "s": "applications", "m": "conversations"}

    def tap() -> str:
        kind = pick([*TAPS, "m", "m", "p", "t", "q", "q", "q", "q", "odd"])
        if kind == "odd":
            return pick(ODD)
        if kind == "q":
            action = pick(["a", "a", "a", "m", "m", "md", "n", "l", "x", "u", "t", "t", "next"])
            index = f":{rng.randrange(4)}" if action in ("a", "m") else ""
            return f"q:{action}:{rng.randrange(1, size['questions'] + 1)}{index}"
        return f"{kind}:{pick(TAPS[kind])}:{rng.randrange(1, size[of.get(kind, 'jobs')] + 1)}"

    def text() -> str:
        what = rng.random()
        if what < 0.45:
            return pick(PLAIN)
        if what < 0.8:
            return "/" + pick(COMMANDS) + pick(["", "", "", " x"])
        name = pick(list(WITH_ARGS))
        return f"/{name}{pick(['', '', '@my_bot', '@second_bot'])} {pick(WITH_ARGS[name])}"

    out = []
    for _ in range(rng.randrange(6, 16)):
        step: dict = {"wait": pick([0, 1, 60, 700, 90000]) if rng.random() < 0.4 else 0}
        if rng.random() < 0.45:
            step["text"] = text()
        else:
            step["tap"] = tap()
            step["on"] = pick(["Карточка", "Карточка", "Карточка", "📌 Сводка", "", None])
            if rng.random() < 0.15:
                step["caption"] = "Подпись"
        if rng.random() < 0.15:
            step["no_edit"] = True
        out.append(step)
    return out


class _Session(BaseSession):
    """Telegram: keeps the calls."""

    def __init__(self) -> None:
        super().__init__()
        self.calls: list = []
        self.no_edit = False

    async def close(self) -> None:
        pass

    async def stream_content(self, *args, **kwargs):   # pragma: no cover
        yield b""

    async def make_request(self, bot, method, timeout=None):
        name = method.__api_method__
        if name == "getMe":
            return BotFullInfo.model_construct(id=2, is_bot=True, first_name="b", username="My_Bot",
                                               active_usernames=["my_bot", "Second_Bot"])
        self.calls.append([name, _body(method)])
        if name == "editMessageText" and self.no_edit:
            raise TelegramBadRequest(method=method, message="message can't be edited")
        if name == "answerCallbackQuery":
            return True
        return Message.model_validate({"message_id": 900, "date": 1,
                                       "chat": {"id": OWNER, "type": "private"}}).as_(bot)


def _body(method) -> dict:
    out = {}
    for key in ("chat_id", "message_id", "text", "caption", "callback_query_id", "disable_web_page_preview"):
        value = getattr(method, key, None)
        if isinstance(value, str | int) and value != "":
            out[key] = value
    if getattr(method, "reply_markup", None) is not None:
        out["buttons"] = [[[b.text, b.callback_data] for b in row] for row in method.reply_markup.inline_keyboard]
    return out


def _update(step: dict, n: int) -> Update:
    chat = {"id": OWNER, "type": "private"}
    sender = {"id": OWNER, "is_bot": False, "first_name": "o"}
    if "text" in step:
        return Update.model_validate({"update_id": n, "message": {
            "message_id": n, "date": 1, "chat": chat, "from": sender, "text": step["text"]}})
    tap = {"id": str(n), "from": sender, "chat_instance": "x", "data": step["tap"]}
    if step["on"] is not None:
        tap["message"] = {"message_id": n, "date": 1, "chat": chat, "text": step["on"],
                          "caption": step.get("caption")}
    return Update.model_validate({"update_id": n, "callback_query": tap})


def _cell(value):
    return json.loads(value) if isinstance(value, str) and value[:1] in ("{", "[") else value


def steady(text: str) -> str:
    """Without the size of the database file and the seconds /pause took."""
    return re.sub(r"заняла [\d.]+ с", "заняла N с", re.sub(r"\d+ КБ", "N КБ", text))


def _case(rng: random.Random) -> dict:
    case = _start(rng)
    steps, answers = _steps(rng, case["db"]), []
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        home, clock = Path(tmp), FakeClock(NOW)
        cfg = _app_cfg(case["cfg"], home)
        prot.save_file(home / "config" / "protected.yaml", ProtectedCfg(companies=case["cfg"]["protected"]))
        shutil.copytree(KB, home / "kb")
        conn = open_db(home / "t.db", clock)
        conn.execute("PRAGMA foreign_keys = OFF")
        _load(conn, case["db"])
        service, session = BotService(cfg, clock), _Session()
        service.refresh_dashboard_soon = lambda *a, **k: None
        dispatcher, bot = build_dispatcher(service, OWNER), Bot("1:x", session=session)

        class Today(date):                          # Python asks the computer's date here, Rust the clock
            @classmethod
            def today(cls):
                return clock.now().astimezone(ZoneInfo(cfg.settings.timezone)).date()

        async def play() -> None:
            for n, step in enumerate(steps, 1):
                clock.advance(1 + step["wait"])
                apply._SENT_CACHE.update(at=None)
                _Day.fixed = date.fromisoformat(Today.today().isoformat())
                session.calls, session.no_edit = [], step.get("no_edit", False)
                try:
                    await dispatcher.feed_update(bot, _update(step, n))
                except Exception:
                    session.calls.append("error")
                answers.append(json.loads(steady(json.dumps(session.calls, ensure_ascii=False))))

        real = cards.next_rating_card
        try:
            with mock.patch.object(jobpipe.clock, "SystemClock", lambda: clock), \
                    mock.patch.object(prot, "date", Today), _calendar(), \
                    mock.patch.object(cards, "next_rating_card", lambda conn: real(conn, _Pick(RATED))):
                asyncio.run(play())
            left = {t: [[_cell(v) for v in r] for r in conn.execute(f"SELECT {c} FROM {t} ORDER BY rowid")]
                    for t, c in TABLES.items()}
            left["control"].sort()
        finally:
            conn.close()
        left["answers.yaml"] = (home / "kb" / "answers.yaml").read_text(encoding="utf-8")
    return {**case, "steps": steps, "answers": answers, "left": left}


def build(cases: int = 25) -> dict:
    rng = random.Random(SEED)
    return {"cases": [_case(rng) for _ in range(cases)]}


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    ap.add_argument("--cases", type=int, default=25)
    ap.add_argument("--out", type=Path, default=OUT)
    args = ap.parse_args(argv)
    args.out.write_text(dump(build(args.cases)), encoding="utf-8", newline="\n")
    print(f"wrote {args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
