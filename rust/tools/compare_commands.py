"""Run the timer commands in Python and in Rust on the same database and compare what they leave (ADR 0049, 0051).

    uv run python rust/tools/compare_commands.py --rust rust/target/release/jobpipe-rs
    ... --only label,digest     only the cases whose name starts so
    ... --seeds 5               as many different databases
    ... --bench                 also peak memory and CPU time, on a database of --rows jobs

Each case is one command, run twice in a row by both programs, each on its own copy of a made-up database with jobs,
applications, tasks and messages in every state. The LLM providers and Telegram are played by a server on this machine
(see `compare.py`): nothing reaches the network, and nothing is read from or written to a real home. Compared are every
table, the output, the exit code and every request (messages to the owner and the pinned dashboard included). Not
compared: the times and random delays. Gmail is not configured, so no command signs in anywhere. Linux only.
"""
from __future__ import annotations

import argparse
import json
import os
import random
import re
import shutil
import sqlite3
import statistics
import sys
import tempfile
import threading
import zlib
from collections import Counter
from collections.abc import Callable
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import NamedTuple

import compare as base
from compare import REPO, Answer, Server, Web, db_of, edit

OWNER, TOKEN = 4242, "1:made-up-token-of-the-tests"
NOW = datetime.now(UTC)
STAMPS = base.WHEN | {"lease_until", "cooldown_until", "breaker_until", "notified_at", "digested_at", "processed_at",
                      "latency_ms", "lease_owner", "answered_at", "auto_tried_at", "llm_queued_at"}
RANDOM = {"retry_in_s", "ms", "tailored_at"}


def ago(hours: float) -> str:
    return (NOW - timedelta(hours=hours)).strftime("%Y-%m-%dT%H:%M:%S.%fZ")


# --- a made-up database ----------------------------------------------------------------------------

COMPANIES = ["Acme Inc.", "Acme", "Beta GmbH", "Gamma Trading", "Ёлка", "Delta, Ltd", "", None]
TITLES = ["C++ Engineer", "Senior C++ Engineer", "Backend  Developer", "backend developer", "Разработчик C++",
          "Quant Developer 🛡", "Data Engineer", None]
PLACES = ["Amsterdam, Netherlands", "Berlin", "Almaty", "London / Dublin", "", None]
TEXTS = ["We offer visa sponsorship and a relocation package. Low-latency C++.", "Remote from anywhere in the world.",
         "Office in Berlin. No visa support.", "Удалённо, поможем с визой. C++ и Linux.",
         "Remote within EMEA. €90k - €120k",
         "x " * 800]
ERRORS = ["Location: no option 'Almaty' in the list", "required fields still empty: Phone; Location",
          "TimeoutError: Page.goto: Timeout 60000ms exceeded.\nCall log:\n  - navigating", "sign in needed",
          "no form fields on the page", "hh response window did not open", "strange thing: with a colon",
          "the form was refused: Please   enter\na valid phone", "httpx.ReadError: gone", "captcha", "",
          "submit selector not found", "daily company application limit", "not on the application form any more"]
JOB_STATES = ["discovered", "prefiltered", "prefiltered", "prefiltered", "labeled", "shortlisted", "skipped", "dropped",
              "closed"]
APP_STATES = ["draft", "ready", "filling", "awaiting_approval", "submitting", "submit_unknown", "apply_failed",
              "apply_failed", "applied", "ghosted", "replied", "interview", "offer", "rejected", "withdrawn"]


def seed(path: Path, rnd: random.Random, jobs: int = 160) -> None:
    conn = sqlite3.connect(path)

    def add(table: str, **row) -> None:
        row = {k: json.dumps(v, ensure_ascii=False) if k.endswith("_json") else v for k, v in row.items()}
        conn.execute(f"INSERT INTO {table}({', '.join(row)}) VALUES ({', '.join('?' * len(row))})", [*row.values()])

    def label() -> dict:
        return {"score": rnd.randint(0, 100), "track": rnd.choice(["hft", "cpp", "backend", ""]),
                "visa": rnd.choice(["explicit", "relocation_only", "unknown", "no"]), "action": "maybe"}

    for i in range(jobs):
        state, text = rnd.choice(JOB_STATES), rnd.choice(TEXTS)
        data = {"visa": rnd.choice(["explicit", "relocation_only", "no", "unknown", None]),
                "remote": rnd.choice(["remote", "onsite", None]), "excerpt": text[:700], "description": text,
                "salary": rnd.choice([None, "€90k - €120k", "1 000 000 ₸ " * 5]),
                "remote_text": rnd.choice([None, "EMEA"]),
                "company": "x", "title": "y", "req_years": rnd.choice([None, 3, 7])}
        data = {k: v for k, v in data.items() if rnd.random() > 0.15}
        if state in ("labeled", "shortlisted", "skipped") and rnd.random() > 0.1:
            data["label"] = label()
        if rnd.random() < 0.1:
            data["label_misses"] = rnd.randint(1, 2)
        when = ago(rnd.choice([1, 30, 24 * 40, 24 * 200]) + i / 100)
        company, title = rnd.choice(COMPANIES), rnd.choice(TITLES)
        if i < jobs // 2:                                    # it has an application: nobody applies to a nameless job
            company, title = company or "Epsilon", title or "Developer"
        add("jobs", id=f"src:{i}", state=state, protected=int(rnd.random() < 0.1), data_json=data, created_at=when,
            updated_at=when, source="src", kind=rnd.choice(["ats", "aggregator", None]),
            company=company, title=title, url=f"https://jobs.example/{i}", location=rnd.choice(PLACES),
            country=rnd.choice(["KZ", "NL", "DE", None]), last_seen=when, fingerprint=f"f{i}",
            posted_at=rnd.choice([None, "soon", ago(24 * rnd.choice([1, 5, 10, 20, 60]) + i / 100)]),
            digested_at=rnd.choice([None, None, ago(50)]))
    for i in range(jobs // 2):
        state, app = rnd.choice(APP_STATES), f"app:{rnd.choice(['greenhouse', 'lever', 'hh'])}:{i}"
        when = ago(rnd.choice([2, 30, 24 * 100, 24 * 300]) + i / 100)
        data = {"platform": rnd.choice(["greenhouse", "generic", "hh", None]), "company": "x", "letter": "long " * 30,
                "owner_manual": rnd.random() < 0.3,
                "artifacts": rnd.choice([{}, {"pdf": "/x/cv.pdf"}, {"tex": "/x/cv.tex", "pdf": ""}])}
        add("applications", id=app, job_id=f"src:{i}", state=state, idempotency_key=f"k{i}", data_json=data,
            created_at=when, updated_at=when)
        for to in rnd.choices(["apply_failed", "apply_failed", "applied", "rejected", "replied"], k=2):
            why = {"error": rnd.choice(ERRORS)} if to == "apply_failed" and rnd.random() > 0.1 else {}
            add("events", ts=ago(rnd.choice([3, 20, 100, 24 * 90]) - i / 100), entity="application", entity_id=app,
                kind="transition", from_state="x", to_state=to, actor="worker", data_json=why)
        if rnd.random() < 0.6:
            # not near 1.25 h or 24 h, where a reminder starts: the two versions run seconds apart
            soon = [-2, 0.4, 0.9, 1.6, 5, 23, 40]
            talks = [{"start": ago(-rnd.choice(soon) - i / 1000), "summary": "Звонок — Acme", "end": None,
                      "url": rnd.choice([None, "", "https://meet.example/x"]),
                      "reminded": rnd.choice([[], [], ["24h"], ["1h"]])}
                     for _ in range(rnd.randint(0, 2))]
            data = {"topic": "ы"} | ({"interviews": talks} if rnd.random() < 0.7 else {})
            add("conversations", id=f"conv:{i}", application_id=rnd.choice([app, None]), channel="gmail",
                data_json=data,
                state=rnd.choice(["draft_ready", "waiting"]), created_at=when, updated_at=when)
            add("messages", id=f"gmail:{i}", conversation_id=f"conv:{i}", channel="gmail", direction="in",
                ext_id=str(i), ts=when, body=rnd.choice(["", "Hello"]), created_at=when,
                data_json={"links": ["https://a.example"], "b": 1}, processed_at=rnd.choice([None, when]))
    for i in range(60):
        status = rnd.choice(["pending", "running", "done", "dead"])
        kind = rnd.choice(["selftest.ok", "selftest.fail", "llm.ping", "apply.fill", "apply.submit", "scan.web"])
        due = ago(rnd.choice([0.1, 2, -5]) + i / 100)
        if status == "pending" and kind == "selftest.fail" and rnd.random() < 0.3:
            due = ago(1)
        when = ago(rnd.choice([1, 24 * 10, 24 * 50]) + i / 100)
        add("tasks", type=kind, payload_json={"word": f"w{i}", "platform": "hh", "app_id": f"app:hh:{i}"},
            status=status,
            attempts=rnd.randint(0, 2), max_attempts=rnd.choice([1, 3, 5]), next_run_at=due, idempotency_key=f"t{i}",
            reclaims=rnd.randint(0, 2), last_error=rnd.choice([None, "superseded by a newer scan", "x" * 700]),
            lease_until=ago(rnd.choice([0.1, -0.1])) if status == "running" else None, created_at=when, updated_at=when)
        add("events", ts=when, entity=rnd.choice(["task", "job", "control", "conversation", "side_effect"]),
            entity_id=str(i), kind="transition", to_state=rnd.choice(["labeled", "done"]), actor="system")
        add("llm_calls", ts=ago(rnd.choice([1, 24 * 36, 24 * 37])), task=rnd.choice(["label", "ping"]),
            provider="gemini", model="m", prompt_version="v1", status=rnd.choice(["ok", "error"]), tokens_in=i,
            tokens_out=2, cost_usd=0.25)
        add("runs", command="run queue", pid=2**22 + i, host=rnd.choice([os.uname().nodename, "elsewhere"]),
            status=rnd.choice(["ok", "running", "failed"]), started_at=when)
    kinds = [("apply:app:{}:submit", "submit"), ("hh_raise:{}", "hh_raise"), ("mail:{}", "email")]
    for i in range(40):
        key, kind = rnd.choice(kinds)
        add("side_effects", key=key.format(f"hh:{i}"), kind=kind,
            status=rnd.choice(["planned", "done", "unknown", "failed"]),
            run_id=rnd.choice([None, 1, 5, 9]), notified_at=rnd.choice([None, ago(1)]),
            data_json=rnd.choice([{}, {"app_id": f"app:hh:{i}"}]),
            created_at=ago(5), updated_at=ago(rnd.choice([5, 24 * 99]) + i))
    for i, ask in enumerate(["Why us?", "What is your notice period?", "Years of Rust?"], 1):
        add("questions", pattern=f"^q{i}$", label=ask, kind="text", created_at=ago(5),
            app_ids_json=[f"app:hh:{i}"])
    for name in ("greenhouse", "lever", "hn", "gone"):
        for h in (40, rnd.choice([2, 20, 35])):
            add("source_runs", source=name, started_at=ago(h + 0.1), finished_at=rnd.choice([None, ago(h + 0.02)]),
                status=rnd.choice(["ok", "partial", "blocked", "skipped"]), fetched=h, new=2, kept=1, dropped=1)
    for name, h in (("laptop", 1.02), ("old", 90.02)):
        add("workers", id=name, last_seen=ago(h))
    for i in range(6):
        add("provider_state", provider=f"p{i}", cooldown_until=rnd.choice([None, ago(1), ago(-1)]),
            consecutive_failures=rnd.choice([0, 0, 1]), breaker_until=rnd.choice([None, ago(1), ago(-1)]))
    flags = {"last_run.queue": ago(0.12), "last_run.collect": ago(rnd.choice([3.02, 14.02])), "last_run.digest": "",
             "last_run.backup": ago(30.02), "digest.last_at": rnd.choice(["", ago(24)]),
             "failures.reported_at": rnd.choice(["", ago(48)]), "selfcheck.queue": rnd.choice(["ok", "fail"]),
             "selfcheck.worker.laptop": "fail", "selfcheck.source.off": "fail", "selfcheck.timer.collect": "fail"}
    for k, v in flags.items():
        add("control", key=k, value=v, updated_at=ago(9))
    conn.commit()
    conn.close()


# --- LLM providers and Telegram ----------------------------------------------------------------------

def label_of(job: dict, h: int) -> dict:
    """An answer an LLM could give: mostly good, with the slips that were seen and the ones pydantic forgives."""
    text = job.get("text") or ""
    points = {"level": h % 31 - 3, "stack": str(h % 26), "legal": float(h % 26), "comp": h % 2 == 0}
    out = {"id": job["id"], "breakdown": points, "track": ["hft", " CPP", "marketing", 5][h % 4],
           "level": ["mid", "Senior", "staff", None][h // 4 % 4],
           "visa": ["explicit", "relocation only", "no", "x"][h // 16 % 4],
           "visa_evidence": [text[9:40], "We sponsor everyone", None, text[:9].upper()][h // 64 % 4],
           "remote_scope": ["worldwide", "emea", "N/A", "kz", "unknown"][h % 5],
           "remote_evidence": [text[:30], "remote!", None][h % 3],
           "action": ["apply_now", "apply-now", "skip", "?"][h % 4],
           "resume_variant": "hft", "reason": "why " * (h % 150), "years": 3}
    return {k: v for i, (k, v) in enumerate(out.items()) if k == "id" or h % 13 != i}


def llm(url: str, body: str, how: str, n: int) -> Answer:
    ask = json.loads(body)
    model, messages = ask["model"], ask["messages"]
    h = zlib.crc32(messages[1]["content"].encode())
    if how == "down":
        return Answer(503, "text/html", b"<html>busy " + b"x" * 300)
    if how == "rough" and "groq" not in url:           # the second provider answers
        return [Answer(429, body=b'[{"error": {"message": "quota"}}]', retry_after="77"),
                Answer(500, body=b'{"error": "oops"}'),
                Answer(200, body=b'{"choices": []}'), Answer(400, body=b'{"error": {"message": null, "code": 3}}'),
                Answer(429), Answer(200, "text/html", b"hello")][zlib.crc32(model.encode()) % 6]
    if "Jobs (JSON):" in messages[1]["content"]:
        jobs = json.loads(messages[1]["content"].split("Jobs (JSON):", 1)[1])
        labels = [label_of(j, zlib.crc32(json.dumps(j).encode())) for j in jobs]
        labels = [x for i, x in enumerate(labels) if (h + i) % 9]                 # it forgets some
        if how == "sloppy" and len(messages) == 2 and labels:
            labels[0]["breakdown"] = [None, {"level": "a lot", "stack": 1.5}, 7][h % 3]
            labels[-1]["id"] = [1, None][h % 2]
            labels[1:1] = [["x"]]
        text = json.dumps({"labels": labels, "note": 1}, ensure_ascii=False)
        if how == "cut" and (len(jobs) > 3 or h % 3 == 0):                        # too long an answer, or bad luck
            text = text[:-4]
    elif '"echo": "' not in messages[1]["content"]:       # questions, a CV, a letter, mail: the golden tests know them
        text = ['{"items": [], "answers": [], "summary": "C++ engineer", "category": "info_request", "questions": [], '
                '"letter": "Hello,\\n\\nI would like to join.", "answer": "Yes", "claims": []}', "Hello", "{}"][
                    max(0, h % 6 - 3)]
    else:
        word = messages[1]["content"].rsplit('"echo": "', 1)[1].split('"')[0]
        text = ['{"ok": true, "echo": "%s"}', '```json\n{"ok": "yes", "echo": "%s"}\n```',
                'Sure: {"ok": 1, "echo": "%s"}!',
                "no json, %s"][h % 4] % word
        if len(messages) > 2 and h % 8 < 4:
            text = '{"ok": true, "echo": "again"}'
    reply = {"choices": [{"message": {"content": text}}], "usage": {"prompt_tokens": n, "completion_tokens": 7}}
    return Answer(200, body=json.dumps(reply, ensure_ascii=n % 2 == 0).encode())


def site(how: str) -> base.Site:
    count = iter(range(10**9))

    def answer(method: str, url: str, body: str) -> Answer:
        n = next(count)
        if url.startswith("https://api.telegram.org/"):
            assert f"/bot{TOKEN}/" in url
            if how == "deaf" and n % 3 == 0:
                return Answer(400, body=b'{"ok": false, "description": "chat not found"}')
            return Answer(200, body=json.dumps({"ok": True, "result": {"message_id": n}}).encode())
        if url.endswith("/chat/completions"):
            return llm(url, body, how, n)
        return Answer(200, "text/plain", b"OK") if url == "https://ping.example/x" else Answer(404)
    return answer


# --- the cases --------------------------------------------------------------------------------------

class Case(NamedTuple):
    args: list[str]
    how: str = "good"
    settings: dict = {}  # noqa: RUF012 (a NamedTuple default, never changed)
    sql: str = ""
    config: Callable[[Path], None] | None = None


def no_quota(home: Path) -> None:
    edit(home / "config" / "llm.yaml", lambda d: d["providers"]["gemini"].update(rpd=0))


def mail_tasks() -> str:
    """A reply to put into Gmail, which is not configured, and the tasks that need the LLM only."""
    draft = {"draft": {"n": 1, "ok": True, "text": "Hello", "reply_to": {
        "addr": "jane@acme.example", "subject": "Re: x", "ext_id": "<1@x>", "references": ""}}}
    out = ["INSERT INTO conversations(id, channel, state, data_json, created_at, updated_at) VALUES "
           f"('c:draft', 'gmail', 'approved', '{json.dumps(draft)}', '{ago(1)}', '{ago(1)}');"]
    for kind, payload in (("inbox.process", {}), ("inbox.reply", {"conv_id": "conv:1"}), ("question.llm", {"qid": 1}),
                          ("inbox.draft", {"conv_id": "c:draft", "key": "draft:c:1"})):
        out.append("INSERT INTO tasks(type, status, payload_json, max_attempts, next_run_at, created_at, updated_at) "
                   f"VALUES ('{kind}', 'pending', '{json.dumps(payload)}', 1, '{ago(1)}', '{ago(1)}', '{ago(1)}');")
    return "".join(out)


CASES = {
    "queue": Case(["run", "queue"]),
    "queue-types": Case(["run", "queue", "--types", "selftest.ok,llm.ping"], "rough"),
    "queue-paused": Case(["run", "queue"], sql="INSERT INTO control VALUES ('paused', '1', '')"),
    "queue-deaf": Case(["run", "queue"], "deaf"),
    "queue-mail": Case(["run", "queue", "--types", "apply.email,inbox.draft,inbox.reply,inbox.process,question.llm"],
                       sql=mail_tasks()),
    "apply": Case(["run", "apply"]),
    "apply-few": Case(["run", "apply", "--limit", "2"], "rough"),
    "apply-paused": Case(["run", "apply"], sql="INSERT INTO control VALUES ('paused', '1', '')"),
    "tailor": Case(["run", "tailor", "--limit", "3"]),
    "tailor-down": Case(["run", "tailor"], "down"),
    "inbox": Case(["run", "inbox"]),
    "inbox-deaf": Case(["run", "inbox"], "deaf"),
    "label": Case(["run", "label"]),
    "label-sloppy": Case(["run", "label", "--limit", "25"], "sloppy", {"label": {"batch_size": 4}}),
    "label-rough": Case(["run", "label"], "rough",
                          {"label": {"min_legal": 9, "senior_tracks": ["hft"], "batch_size": 7}}),
    "label-cut": Case(["run", "label"], "cut", {"label": {"batch_size": 6}}),
    "label-down": Case(["run", "label"], "down"),
    "label-quota": Case(["run", "label"], config=no_quota),
    "label-budget": Case(["run", "label"], settings={"label": {"daily_max_jobs": 1}}),
    "digest": Case(["run", "digest"]),
    "digest-dry": Case(["run", "digest", "--dry-run"]),
    "digest-deaf": Case(["run", "digest"], "deaf"),
    "digest-muted": Case(["run", "digest"], sql=f"INSERT INTO control VALUES ('mute.until', '{ago(-3)}', '')"),
    "retention": Case(["run", "retention"]),
    "retention-dry": Case(["run", "retention", "--dry-run"]),
    "backup": Case(["backup"], settings={"backup": {"keep": 1, "upload_cmd": ["test", "-s", "{path}"]}}),
    "selfcheck": Case(["selfcheck"]),
    "selfcheck-rough": Case(["selfcheck"], "rough"),
    "selfcheck-deaf": Case(["selfcheck"], "deaf"),
    "selfcheck-muted": Case(["selfcheck"], sql=f"INSERT INTO control VALUES ('mute.until', '{ago(-3)}', '')"),
    "selfcheck-paused": Case(["selfcheck"], sql="INSERT INTO control VALUES ('paused', '1', '')"),
    "selfcheck-well": Case(["selfcheck"], sql="DELETE FROM source_runs; DELETE FROM tasks; DELETE FROM side_effects; "
                           "DELETE FROM workers WHERE id = 'old'; DELETE FROM control WHERE key LIKE 'last_run%'"),
}


def make_home(root: Path, db: Path, case: Case) -> Path:
    root.mkdir()
    shutil.copytree(REPO / "config.example", root / "config")
    shutil.copytree(REPO / "config.example" / "kb", root / "kb")
    (root / "data" / "artifacts" / "app").mkdir(parents=True)
    shutil.copy(db, db_of(root))
    for name, hours in (("old.png", 24 * 20), ("new.png", 2), ("old.pdf", 24 * 20)):
        f = root / "data" / "artifacts" / "app" / name
        f.write_bytes(b"x")
        os.utime(f, (NOW.timestamp() - hours * 3600,) * 2)
    (root / "test.env").write_text(f"TELEGRAM_BOT_TOKEN={TOKEN}\nGEMINI_API_KEY=made-up-key-1\n"
                               f"GROQ_API_KEY=made-up-key-2\n")

    def settings(d: dict) -> None:
        d["telegram"] = {**d.get("telegram", {}), "owner_id": OWNER}
        d["selfcheck"] = {**(d.get("selfcheck") or {}), "ping_url": "https://ping.example/x"}
        for k, v in case.settings.items():
            d[k] = {**(d.get(k) or {}), **v}

    def models(d: dict) -> None:
        d["retry_backoff_s"] = 0
        for p in d["providers"].values():
            p.update(rpm=10**6, rpd=10**6, trains_on_data=False)       # personal prompts go out, too
        d["providers"]["groq"]["enabled"] = True
        for t in d["tasks"].values():
            t["chain"] = ["gemini"]
        d["tasks"]["label"]["chain"] = ["gemini", "groq", "gemini/gemini-flash-latest"]

    edit(root / "config" / "settings.yaml", settings)
    edit(root / "config" / "llm.yaml", models)
    if case.config:
        case.config(root)
    if case.sql:
        conn = sqlite3.connect(db_of(root))
        conn.executescript(case.sql)
        conn.close()
    return root


def command(which: str, rust: str, url: str, home: Path, args: list[str]) -> list[str]:
    if which == "rust":
        return [rust, *args, "--replay", url]
    return [sys.executable, str(Path(__file__).resolve()), "--child", url, "--home", str(home), *args]


def python_child(url: str, home: str, args: list[str]) -> int:
    return base.python_child(url, home, False, args)


# --- comparing ---------------------------------------------------------------------------------------

def plain(text: str) -> str:
    """The same words of two JSON parsers, and numbers Python prints with a needless `.0`."""
    text = re.sub(r"not valid JSON: [^\n\";)]*", "not valid JSON", text)
    text = re.sub(r"transport: [^\n\";)]*", "transport", text)
    text = re.sub(r"malformed response: [^\n\";)]*", "malformed response", text)
    text = re.sub(r"(RuntimeError|config): Gmail", "Gmail", text)
    text = re.sub(r"until 20\d\d-\d\d-\d\dT[\d:.]*Z?", "until TIME", text)
    text = re.sub(r"📌 jobpipe · [\d.]+ [\d:]+", "📌 jobpipe · TIME", text)
    text = re.sub(r"jobpipe-\d{8}-\d{6}\.db", "jobpipe-TIME.db", text)
    text = re.sub(r"/[\w/.-]*?/jobpipe-commands-\w+/\w+/[\w-]+/", "HOME/", text)
    text = re.sub(r"(\d)\.\d h ago", r"\1.x h ago", text)      # the second program runs some seconds later
    return re.sub(r"(limit \d+)\.0 h", r"\1 h", text)


def rows(db: Path) -> dict[str, list]:
    out = base.tables(db)
    for name, table in out.items():
        for r in table:
            for k, v in r.items():
                if k in STAMPS and v is not None:
                    r[k] = "set"
                elif k.endswith("_json") and v is not None:
                    data = json.loads(v) if isinstance(v, str) else v       # the order of keys means nothing
                    if isinstance(data, dict):
                        data = {a: "random" if a in RANDOM else b for a, b in data.items()}
                    r[k] = json.loads(plain(json.dumps(data, ensure_ascii=False)))
                elif isinstance(v, str):
                    r[k] = plain(v)
            key = r["key"] if name == "control" else r.get("entity_id", "") if name == "events" else ""
            if re.search(r"last_at|reported_at|backup_checked|^last_run", key):          # the value is a time
                r.update({k: "set" if r[k] else r[k] for k in ("value", "from_state", "to_state") if k in r})
    # the rest of a table is compared in its own order
    out["control"].sort(key=lambda r: r["key"])
    return out


def asked(got: dict) -> list:
    """Method, address and body; the user agent only where it is ours."""
    out = []
    for method, scheme, host, path, query, body, agent, _ in got["requests"]:
        # the letters are unescaped first: a time of day in the pinned message hides behind \u.... otherwise
        body = json.loads(plain(json.dumps(json.loads(body), ensure_ascii=False))) if body else ""
        out.append((method, f"{scheme}://{host}{path}", query, body,
                    "" if "telegram" in host or "ping" in host else agent))
    return out


def differences(what: str, p, r) -> int:
    if p == r:
        return 0
    if not isinstance(p, list):
        p, r = [p], [r]
    print(f"  DIFFERENT {what}: python {len(p)}, rust {len(r)}")
    shown = [(x, y) for x, y in zip(p, r, strict=False) if x != y][:3] or [(p[len(r):][:1], r[len(p):][:1])]
    for x, y in shown:
        if isinstance(x, dict) and isinstance(y, dict):
            x, y = ({k: v for k, v in a.items() if v != b.get(k)} | {"id": a.get("id") or a.get("key")}
                    for a, b in ((x, y), (y, x)))
        x, y = str(x), str(y)
        at = max(0, next((i for i, (c, d) in enumerate(zip(x, y, strict=False)) if c != d), 0) - 100)
        print(f"    python {x[at:at + 400]}\n    rust   {y[at:at + 400]}")
    return 1


def check(name: str, case: Case, args, url: str, db: Path, work: Path) -> int:
    homes = {w: make_home(work / w, db, case) for w in ("python", "rust")}
    bad = 0
    for i in (1, 2):
        got = {}
        base.same_hour(30)
        for w, home in homes.items():
            Web.site = staticmethod(site(case.how))
            got[w] = base.run(command(w, args.rust, url, home, case.args), home, (0, 1))
        p, r = got["python"], got["rust"]
        if "Traceback" in p["err"]:
            print("  python crashed: " + " | ".join(p["err"].strip().splitlines()[-6:]))
        wrong = differences("exit code", p["code"], r["code"])
        wrong += differences("output", plain(p["out"]).splitlines(), plain(r["out"]).splitlines())
        wrong += differences("requests", asked(p), asked(r))
        left, right = (rows(db_of(h)) for h in homes.values())
        for table in left:
            wrong += differences(table, left[table], right[table])
        files = [sorted(plain(str(f.relative_to(h))) for f in (h / "data").rglob("*") if "jobpipe.db" not in f.name)
                 for h in homes.values()]
        wrong += differences("files", *files)
        sent = Counter("telegram" if "telegram" in a[1] else "llm" if "completions" in a[1] else "ping"
                       for a in asked(r))
        print(f"{'NOT EQUAL' if wrong else 'EQUAL'}  {name}, run {i}: exit {r['code']}, {dict(sent)}, "
              f"{(plain(r['out']).splitlines() or [''])[0][:110]}", flush=True)
        bad += wrong
    return bad


def bench(args, url: str, work: Path) -> None:
    """Every command once on a database as long as the one in production."""
    from jobpipe.adapters.storage.db import open_db

    db = work / "big.db"
    open_db(db).close()
    seed(db, random.Random(1), 400)
    base.pad(db, args.rows)
    print(f"\n{args.rows} jobs stored; median of {args.repeat}\n{'':12}{'':8}{'peak MB':>9}{'CPU s':>8}{'wall s':>8}")
    for name in ("queue", "label", "digest", "retention", "backup", "selfcheck"):
        for w in ("python", "rust"):
            got = []
            for i in range(1 if name == "retention" else args.repeat):    # it takes half a minute
                home = make_home(work / f"bench-{name}-{w}-{i}", db, CASES[name])
                Web.site = staticmethod(site("good"))
                got.append(base.run(command(w, args.rust, url, home, CASES[name].args), home, (0, 1)))
                shutil.rmtree(home)
            med = {k: statistics.median(g[k] for g in got) for k in ("mb", "cpu", "wall")}
            print(f"{name:12}{w:8}{med['mb']:9.1f}{med['cpu']:8.2f}{med['wall']:8.2f}", flush=True)


def main() -> int:
    if sys.argv[1:2] == ["--child"]:
        return python_child(sys.argv[2], sys.argv[4], sys.argv[5:])
    ap = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    ap.add_argument("--rust", default=str(REPO / "rust" / "target" / "release" / "jobpipe-rs"))
    ap.add_argument("--only", default="")
    ap.add_argument("--seeds", type=int, default=1)
    ap.add_argument("--bench", action="store_true")
    ap.add_argument("--no-parity", action="store_true")
    ap.add_argument("--rows", type=int, default=52000)
    ap.add_argument("--repeat", type=int, default=3)
    args = ap.parse_args()
    args.rust = str(Path(args.rust).resolve())
    from jobpipe.adapters.storage.db import open_db

    server = Server(("127.0.0.1", 0), Web)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{server.server_port}"
    bad = 0
    with tempfile.TemporaryDirectory(prefix="jobpipe-commands-") as tmp:
        for s in range(0 if args.no_parity else args.seeds):
            db = Path(tmp) / f"seed{s}.db"
            open_db(db).close()
            seed(db, random.Random(s))
            base.checkpoint(db)
            for name, case in CASES.items():
                if name.startswith(tuple(args.only.split(","))):
                    work = Path(tmp) / f"s{s}{name.replace('-', '_')}"
                    work.mkdir()
                    bad += check(name, case, args, url, db, work)
                    shutil.rmtree(work)
        if args.bench:
            bench(args, url, Path(tmp))
    server.shutdown()
    print("all equal" if not bad else f"{bad} difference(s)")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
