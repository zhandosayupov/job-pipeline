"""Golden answers for the inbox (ADR 0049): recruiter mail and messages, reply drafts, applications sent by e-mail.

    uv run python tools/rust_golden_inbox.py            # rewrite tests/fixtures/rust_golden_inbox.json
    uv run python tools/rust_golden_inbox.py --cases 5000 --out /tmp/big.json    # a larger run, not for the repo

A scenario is a small database, a config and a list of steps: mail that arrives, messages of the other channels, the
owner's taps and texts, tasks. The LLM, Gmail and the calendar answer from a script that is in the file, too. For every
step the file holds the answer, the messages to the owner, the prompts sent to the LLM and the mail that was written;
at the end the tables. An approval is a state of a conversation and its events: there is no table of approvals.
The Rust side is `rust/crates/jobpipe-mail/tests/golden_inbox.rs`. Every name and text is made up.
"""
from __future__ import annotations

import argparse
import datetime
import hashlib
import json
import random
import re
import shutil
import sqlite3
import sys
import tempfile
from datetime import UTC, timedelta
from email.header import Header
from email.utils import format_datetime
from pathlib import Path
from types import SimpleNamespace
from unittest import mock
from zoneinfo import ZoneInfo

import httpx
from rust_golden import dump
from rust_golden_gates import _calendar, _Day
from rust_golden_mail import Wire, latin

from jobpipe.adapters.storage.db import open_db
from jobpipe.clock import FakeClock, iso
from jobpipe.config.settings import AppConfig, InboxCfg, LLMConfig, Paths, PolicyCfg, Secrets, Settings
from jobpipe.domain.message import InMessage
from jobpipe.ports.llm import LLMHTTPError, LLMResponse
from jobpipe.services import calendar as cal
from jobpipe.services import control, email_apply, inbox, reply
from jobpipe.services import kb as kbmod
from jobpipe.services.collect import Collector
from jobpipe.services.llm_router import Router
from jobpipe.services.prompts import PromptStore
from jobpipe.services.queue import Queue
from jobpipe.workers import handlers

REPO = Path(__file__).resolve().parents[1]
OUT = REPO / "tests" / "fixtures" / "rust_golden_inbox.json"
KB_DIR = REPO / "config.example" / "kb"
KB = kbmod.load(KB_DIR)
ICS = (REPO / "tests" / "fixtures" / "mail" / "busy.ics").read_text(encoding="utf-8")
SEED = 20261225
NOW = datetime.datetime(2026, 11, 26, 6, 0, tzinfo=UTC)
LLM = {"providers": {"p": {"base_url": "https://llm.example.com/v1", "key_env": "K", "models": [{"id": "m"}]}},
       "retry_backoff_s": 0}

COMPANIES = ["Acme", "Acme Labs", "Beta Corp", "Gamma", "Ромашка", "ООО Ромашка", "C++ Labs", "Co",
             "Delta-Systems Inc.", "Epsilon B.V.", "", "Straße AG"]
TITLES = ["C++ Engineer", "Senior Backend Engineer", "Backend Developer", "Разработчик C#", "SRE", "Data Engineer",
          "Go Developer (Remote)", "C++ Engineer"]
STATES = ["applied"] * 6 + ["submit_unknown"] * 3 + ["replied", "screening", "interview", "offer", "ghosted", "ghosted",
                                                     "rejected", "withdrawn", "filling", "apply_failed"]
PEOPLE = [("Jane Recruiter", "jane@{c}.example"), ("Мария Иванова", "maria@{c}.example"), ("", "hr@{c}.example"),
          ("{c} Talent Team", "jobs@{c}.example"), ("{c} Hiring", "no-reply@greenhouse-mail.io"),
          ("Ann (HR)", "ann@mail.{c}.example"), ("Olga O'Neil", "olga@gmail.example"),
          ("{c}", "no-reply@{c}.example"), ("LinkedIn", "messages@linkedin.com"), ("hh.kz", "noreply@hh.kz"),
          ("News", "digest@news.example"), ("Calendar", "notifications@{c}.example")]
SUBJECTS = ["{t} at {c}", "{t} at {c}: a few questions", "Your application to {c}", "Re: {t}", "Собеседование в {c}",
            "Hello", "Dinner on Friday", "Вакансия {t}", "", "Interview with {c}", "An offer from {c}",
            "Длинная тема про вакансию {t} в компании {c}, " * 3]
SENTENCES = [
    "What is your notice period?", "What are your salary expectations?", "Are you authorized to work in Germany?",
    "Will you require visa sponsorship?", "What is your citizenship?", "Why are you leaving your current job?",
    "Can you share two references?", "Are you willing to relocate?", "What is your English level?",
    "When would you be free for a call?", "Do you have experience with Rust?", "Would you accept our offer?",
    "What is your\nearliest start date?", "Do you like Kafka?", "Когда вы сможете приступить?",
    "Какие у вас зарплатные ожидания?", "Готовы ли вы к переезду?", "Нужна ли вам виза?", "Какой у вас опыт с Go?",
    "Когда вам удобно созвониться?", "Почему вы уходите с текущего места?", "Есть ли рекомендации?",
    "Thank you for applying.", "We have received your application.", "Спасибо за отклик!",
    "Unfortunately we will not be moving forward.", "К сожалению, мы не готовы сделать вам предложение.",
    "We would like to invite you to an interview.", "Приглашаем вас на собеседование.",
    "Pick a time: https://calendly.com/{c}/30min.", "Book here: https://cal.com/{c}/45, please",
    "Please send us your CV.", "Пришлите резюме, пожалуйста.", "We are hiring for the {t} position.",
    "The office moves next week.", "I saw your profile and it looks great.", "Наша команда делает поиск.",
    "{c} is a trading company.", "We use C++, Python and Kafka.",
    "1. How many years of C++ do you have?\n2. Do you know Go?",
    "- Where are you based?", "> an old line", "x" * 420,
]
NEXT = [" ", " ", "\n", "\n\n"]
REPLIES = [
    "Hello Jane,\n\nThank you for reaching out about the role.\n\nBest regards,\nAlex Example",
    "Hello,\n\nThank you. I will follow up on the rest.\n\nKind regards\nAlex Example",
    "Здравствуйте, Мария!\n\nСпасибо за сообщение, буду рад пообщаться.\n\nС уважением,\nAlex Example",
    "Hello,\n\nI have 9 years of Rust at Google.\n\nBest regards,\nAlex Example",
    "I cut p99 latency of the ranking service by 35% with C++ and Linux.",
    "I cut p99 latency by 80%. I led 40 engineers and know Erlang and Haskell.",
    "Hi {{NAME}}, write to {{EMAIL}}. Thanks!\nAlex", "Спасибо.\n{{NAME}}", "  \n", "Thanks,\n\nI know Go and gRPC.",
    "word " * 260, "word " * 261, "x" * 4001, "I have 3 years of experience with C++.\n\nRegards,\nAlex",
]
EDITS = [("Thank", "thank"), ("Hello", "Hi"), (".", ""), ("\n\n", "\n"), ("I ", "We "), ("С уважением", "Спасибо"),
         ("e", "a"), ("Best regards", "Best")]
OWN_WORDS = ["5000 EUR gross.", "Tuesday afternoon works.", " завтра после 14:00 ", "/cancel", "отмена",
             "готов обсудить: 100%", "a \"quoted\" 'answer'", "[[ВПИШИ: ещё]]"]
WHATSAPP = ["+7 701 123 45 67 Olga\nHi! {c} here about the {t} role. What is your notice period?", "Olga, {c}\n{b}",
            "+7 701 123 45 67", "\n\n", "8(701)123-45-67 - Ольга -\r\n{b}", "+77011234567\n{b}", "12345 Ann\n{b}",
            "Ann\n   ", "-,\n{b}"]
LINKS = ["https://hh.kz/vacancy/{n}?from=letter", "https://hh.kz/employer/{n}",
         "https://hh.kz/search/vacancy?text=C%2B%2B",
         "https://click.hh.kz/r?to=https%3A%2F%2Fhh.ru%2Fvacancy%2F{n}%3Fa", "https://almaty.hh.kz/vacancy/{n}",
         "https://click.hh.kz/r?to=https%253A%252F%252Fhh.kz%252Femployer%252F{n}", "https://example.com/vacancy/{n}",
         "https://xhh.kz/vacancy/{n}", "https://hh.kz/vacancy/%D0%B9%FF{n}",
         "http://hh.ru/vacancy/{n}/employer/1"]
LINK_TEXTS = ["C++ разработчик", "Senior Developer", "Delta Systems", "Эпсилон", "", "Go", "SRE, ночные смены"]
ALERT_LINES = ["Senior C++ Engineer", "Acme Trading", "Amsterdam, Netherlands", "", "  ",
               "Low Latency Developer (Remote)", "Beta Labs", "Remote", "Jobs similar to yours", "\x0b", "Алматы",
               "View job: https://www.linkedin.com/comm/jobs/view/{n}/?trackingId=A",
               "view JOB:https://linkedin.com/jobs/view/{n}",
               "View job: https://kz.linkedin.com/jobs/view/{n}/", "View job: https://notlinkedin.com/jobs/view/{n}/"]
TABLES = {
    "jobs": "SELECT id, state, protected, source, kind, company, title, url, location, country, posted_at, "
            "fingerprint, drop_rule, duplicate_of, last_seen, data_json, updated_at FROM jobs ORDER BY rowid",
    "applications": "SELECT id, job_id, state, idempotency_key, data_json, created_at, updated_at FROM applications "
                    "ORDER BY rowid",
    "conversations": "SELECT rowid, id, application_id, channel, state, data_json, created_at, updated_at "
                     "FROM conversations ORDER BY rowid",
    "messages": "SELECT id, conversation_id, channel, direction, ext_id, thread_key, from_addr, from_name, subject, "
                "ts, category, body, data_json, created_at, processed_at FROM messages ORDER BY rowid",
    "tasks": "SELECT id, type, payload_json, status, attempts, max_attempts, next_run_at, idempotency_key, last_error, "
             "created_at, updated_at FROM tasks ORDER BY id",
    "events": "SELECT ts, entity, entity_id, kind, from_state, to_state, actor, data_json FROM events ORDER BY id",
    "control": "SELECT key, value, updated_at FROM control ORDER BY key",
    "side_effects": "SELECT key, kind, status, run_id, data_json, created_at, updated_at FROM side_effects "
                    "ORDER BY key",
    "source_runs": "SELECT source, started_at, finished_at, status, fetched, new, kept, dropped, closed, error "
                   "FROM source_runs ORDER BY id",
    "llm_calls": "SELECT ts, task, provider, model, prompt_version, status, tokens_in, tokens_out FROM llm_calls "
                 "ORDER BY id",
}


# --- what the world outside answers

class _Chat:
    def __init__(self) -> None:
        self.sent: list = []

    def send(self, text, *, silent=False, buttons=None) -> bool:
        self.sent.append([text, silent, buttons or []])
        return True


class _Model:
    """Makes up an answer that fits the prompt, and keeps the answers and the prompts."""

    def __init__(self, rng: random.Random, short: bool) -> None:
        self.rng, self.short = rng, short
        self.answers: list = []
        self.prompts: list = []

    def complete(self, provider, api_key, request) -> LLMResponse:
        text = "\n".join(m["content"] for m in request.messages)
        self.prompts.append(_short(request.messages) if self.short else request.messages)
        status = self.rng.choices([200, 400, 429], [30, 2, 1])[0]
        writes = "You draft a short, polite reply" in text
        said = "no" if status != 200 else self._reply(text) if writes else self._triage(text)
        self.answers.append([status, said])
        if status != 200:
            raise LLMHTTPError(status=status, message=said)
        return LLMResponse(text=said)

    def _triage(self, prompt: str) -> str:
        pick = self.rng.choice
        asked = re.findall(r"[^.!?\n]{5,}\?", prompt)
        questions = self.rng.sample(asked, min(len(asked), self.rng.randrange(4)))
        if self.rng.random() < 0.3:
            questions.append(pick(["Are you a wizard?", "", "why?", "?"]))
        out = {"category": pick(["invite", "screening_question", "screening_question", "info_request", "other", "ack",
                                 "rejection", "spam", " Invite ", "job_alert", "odd"]),
               "questions": questions,
               "topics": self.rng.sample(["visa", "offer", "compensation", "odd", "relocation"], 2),
               "summary": pick(["A question.", "", "Рекрутер спрашивает", "y" * 301])}
        for name in ("questions", "topics", "summary"):
            if self.rng.random() < 0.1:
                del out[name]
        return pick(["{}", "```json\n{}\n```", "Sure: {}"]).replace("{}", json.dumps(out, ensure_ascii=False))

    def _reply(self, prompt: str) -> str:
        pick = self.rng.choice
        text = pick(REPLIES)
        lists = re.findall(r"^\[.*\]$", prompt, re.M)
        fixed = [q["answer"] for q in json.loads(lists[0])] if lists else []
        holes = json.loads(lists[1]) if len(lists) > 1 else []
        for part in [*fixed, *holes]:
            if self.rng.random() < 0.6:
                part = pick([part, part, part.upper(), part.replace(" ", "  ")])
                text = pick([f"{part}\n\n{text}", text.replace("\n\n", f"\n\n{part}\n\n", 1), f"{text}\n{part}"])
        out = json.dumps({"reply": text}, ensure_ascii=False)
        return pick([out] * 12 + ["{}", "no json", '{"reply": null}', out[:-1]])


def _short(messages: list[dict]) -> str:
    return hashlib.sha1("\x00".join(f"{m['role']}\x00{m['content']}" for m in messages).encode()).hexdigest()


class _Gmail:
    def __init__(self) -> None:
        self.boxes: dict[str, list] = {"inbox": [], "sent": []}
        self.drafts: list[str] = []
        self.broken = False

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        return None

    def fetch_new(self, folder, cursor, *, since, limit):
        box, last = self.boxes[folder], (cursor or {}).get("last_uid", 0)
        return box[last:last + limit], {"uidvalidity": 1, "last_uid": min(len(box), last + limit)}

    def append_draft(self, raw: bytes) -> None:
        if self.broken:
            raise type("ImapError", (Exception,), {})("connection reset")
        self.drafts.append(_steady(latin(raw)))


class _Smtp(Wire):
    """`send_message` of smtplib without a server. The names of the errors are those of the Rust version."""

    def __init__(self, end: str, taken: list) -> None:
        super().__init__()
        self.end, self.out = end, taken

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        return None

    def sendmail(self, *args, **kwargs):
        if self.end in ("Unknown", "NotSent"):
            raise type(self.end, (Exception,), {})("broken")
        super().sendmail(*args, **kwargs)
        self.out.append([self.taken["to"], _steady(self.taken["raw"])])
        return {}


def _steady(raw: str) -> str:
    """Without the date and the random ids."""
    raw = re.sub(r"(?m)^(?:Date|Message-ID):.*\n(?:[ \t].*\n)*", "", raw)
    return re.sub(r"={15}\d{19}==", "BOUNDARY", raw)


# --- made-up input

def _tables(rng: random.Random) -> dict:
    jobs, apps, effects = [], [], []
    for i in range(1, rng.randrange(2, 7)):
        mail = i > 1 and rng.random() < 0.4
        state = rng.choice(["submitting"] * 9 + ["applied"]) if mail else rng.choice(STATES)
        when = iso(NOW - timedelta(days=rng.choice([0, 1, 4, 20, 22, 40]), seconds=rng.randrange(3)))
        extra = {"apply_email": rng.choice(["jobs@acme.example", "cv@beta.example", None]), "email_plain": True}
        jobs.append({"id": f"x:{i}", "state": "shortlisted", "source": "hn" if mail else "greenhouse", "kind": "ats",
                     "company": rng.choice(COMPANIES), "title": rng.choice(TITLES),
                     "url": f"https://news.ycombinator.com/item?id={i}" if mail else f"https://example.com/{i}",
                     "country": rng.choice(["DE", "KZ", "NL", None]), "data_json": {"extra": extra} if mail else {},
                     "created_at": when, "updated_at": when})
        files = {"pdf": "@home/cv.pdf", "letter": "@home/letter.txt"}
        files = {k: v for k, v in files.items() if rng.random() < 0.85}
        if rng.random() < 0.1:
            files["pdf"] = "@home/gone.pdf"
        apps.append({"id": f"app:{i}", "job_id": f"x:{i}", "state": state, "idempotency_key": f"apply:{i}",
                     "data_json": {"artifacts": files}, "created_at": when, "updated_at": when})
        if mail or rng.random() < 0.8:
            status = rng.choice(["planned"] * 9 + ["unknown"]) if mail else rng.choice(["unknown", "planned", "done"])
            effects.append({"key": f"apply:{i}", "kind": "submit", "status": status, "data_json": {},
                            "created_at": when, "updated_at": when})
    return {"jobs": jobs, "applications": apps, "side_effects": effects}


def _config(rng: random.Random) -> dict:
    pick = rng.choice
    topics = PolicyCfg().sensitive_topics
    policy = {"autonomy": {"reply": pick(["L1", "L2", "L2"])}, "l2_min_clean_approvals": pick([0, 0, 1, 20]),
              "work_authorized_countries": pick([["KZ"], ["KZ", "DE"], []]),
              "visa_when_country_unknown": pick(["ask", "needs_sponsorship"]),
              "sensitive_topics": pick([topics, topics, ["compensation", "visa"], []])}
    if rng.random() < 0.5:
        policy["sensitive_answers"] = pick([
            {"default": "ask"}, {"visa": "preapproved", "compensation": "posting_range"},
            {"compensation": "salary_rule", "visa": "work_authorization", "default": "work_authorization"}, {}])
    return {"timezone": pick(["Asia/Almaty", "Asia/Almaty", "Europe/Berlin", "UTC"]), "policy": policy,
            "inbox": {"gmail_user": pick([None, "Alex@Example.com"]), "max_per_run": pick([200, 2]),
                      "body_chars": pick([6000, 6000, 300]), "ghosted_after_days": pick([21, 3]),
                      "ignore_senders": pick([[], ["news.example"]])},
            "calendar": pick([None, None, "busy", "gone"]), "kb": rng.random() < 0.95, "llm": rng.random() < 0.8,
            "tasks": pick([["triage", "reply"]] * 9 + [["reply"]])}


class _Writer:
    """Mail and messages about the jobs of a scenario."""

    def __init__(self, rng: random.Random, jobs: list[dict]) -> None:
        self.rng, self.jobs, self.n = rng, jobs, 0
        self.ids: list[str] = ["<gone@acme.example>"]

    def _fill(self, text: str, job: dict) -> str:
        slug = re.sub(r"[^a-z]", "", job["company"].lower()) or "acme"
        in_address = "@" in text or "https://" in text
        return text.replace("{c}", slug if in_address else job["company"]).replace("{t}", job["title"])

    def body(self, job: dict) -> str:
        parts = [self._fill(self.rng.choice(SENTENCES), job) for _ in range(self.rng.randrange(1, 6))]
        return "".join(p + self.rng.choice(NEXT) for p in parts).strip()

    def mail(self, now: datetime.datetime) -> list:
        """[folder, raw, thread] of a mail to the owner."""
        rng, pick = self.rng, self.rng.choice
        job = pick(self.jobs)
        name, addr = (self._fill(x, job) for x in pick(PEOPLE))
        subject, body, kind, extra = self._fill(pick(SUBJECTS), job), self.body(job), "text/plain", ""
        invite = None
        site = addr.rpartition("@")[2]
        if site == "hh.kz" and rng.random() < 0.7:
            links = [(pick(LINKS).replace("{n}", str(100 + rng.randrange(4))), pick(LINK_TEXTS)) for _ in range(6)]
            body = "".join(f'<p><a href="{h}">{t}</a></p>\n' for h, t in links)
            subject, kind, extra = pick(["Новые вакансии", "Подборка"]), "text/html", "List-Id: <v.hh.kz>\n"
        elif site == "linkedin.com" and rng.random() < 0.7:
            addr, subject = "jobalerts-noreply@linkedin.com", "New job alert"
            body = "\n".join(pick(ALERT_LINES).replace("{n}", str(100 + rng.randrange(4))) for _ in range(16))
        elif rng.random() < 0.12:
            invite = self.invite(now)
        elif rng.random() < 0.08:
            extra = "Auto-Submitted: auto-generated\n"
        return ["inbox", self._raw(name, addr, subject, body, kind, extra, now, invite), self._thread()]

    def invite(self, now: datetime.datetime) -> str:
        start = now + timedelta(minutes=self.rng.choice([-3000, 50, 60, 600, 1500, 9000]))
        link = self.rng.choice(["LOCATION:https://meet.google.com/abc-defg-hij\n", "LOCATION:Office\n", ""])
        what = self.rng.choice(["Tech interview", "Звонок", ""])
        events = [f"BEGIN:VEVENT\nUID:int-{self.rng.randrange(3)}\nDTSTART:{t:%Y%m%dT%H%M%SZ}\n"
                  f"DTEND:{t + timedelta(hours=1):%Y%m%dT%H%M%SZ}\nSUMMARY:{what}\n"
                  f"{link}END:VEVENT\n" for t in (start, start + timedelta(days=1))]
        return "BEGIN:VCALENDAR\n" + "".join(events[:self.rng.choice([1, 1, 2])]) + "END:VCALENDAR\n"

    def _thread(self) -> str | None:
        return self.rng.choice(["T1", "T2", "T3", "T4", f"T{self.n + 10}", f"T{self.n + 10}", None])

    def _raw(self, name, addr, subject, body, kind, extra, now, invite=None) -> str:
        self.n += 1
        mid = f"<m{self.n}@{addr.rpartition('@')[2]}>"
        before = self.rng.sample(self.ids, min(len(self.ids), self.rng.choice([0, 0, 0, 1, 2])))
        if before:
            extra += f"In-Reply-To: {before[-1]}\n"
            if self.rng.random() < 0.5:
                extra += f"References: {' '.join(before)}\n"
        self.ids.append(mid)
        shown = json.dumps(name) if name.isascii() else Header(name, "utf-8").encode()
        sender = f"{shown} <{addr}>" if name else addr
        date = format_datetime(now - timedelta(seconds=self.rng.randrange(90000)))
        head = (f"From: {sender}\nTo: alex@example.com\nSubject: {Header(subject, 'utf-8', maxlinelen=9999).encode()}\n"
                f"Date: {date}\nMessage-ID: {mid}\n{extra}MIME-Version: 1.0\n")
        if invite is None:
            return f"{head}Content-Type: {kind}; charset=\"utf-8\"\n\n{body}\n"
        return (f"{head}Content-Type: multipart/mixed; boundary=\"B\"\n\n--B\n"
                f"Content-Type: {kind}; charset=\"utf-8\"\n\n{body}\n--B\n"
                f"Content-Type: text/calendar; charset=\"utf-8\"\n\n{invite}--B--\n")

    def own(self, text: str, thread: str | None, now: datetime.datetime) -> list:
        """The owner's answer, as Gmail keeps it among the sent mail."""
        for old, new in self.rng.sample(EDITS, self.rng.choice([0, 0, 1, 2])):
            text = text.replace(old, new, self.rng.choice([1, 3]))
        if self.rng.random() < 0.6:
            text = re.sub(r"\[\[.*?\]\]", "5000 EUR", text)
        return ["sent", self._raw("Alex Example", "alex@example.com", "Re: x", text, "text/plain", "", now), thread]

    def message(self, now: datetime.datetime) -> dict:
        """A message of a chat, as the worker API builds it."""
        self.n += 1
        channel, chat = self.rng.choice([("telegram", "42"), ("telegram", "43"), ("hh", "hh:7"), ("hh", "hh:8")])
        job = self.rng.choice(self.jobs)
        return {"channel": channel, "ext_id": f"{chat}:{self.rng.choice([self.n, 1])}", "ts": iso(now),
                "from_addr": self.rng.choice(["@olga_hr", "tg:42", "hh:Acme"]), "text": self.body(job),
                "from_name": self.rng.choice(["Olga", "Мария", "", "Acme HR"]), "thread_key": chat,
                "direction": self.rng.choice(["in"] * 5 + ["out"])}


# --- the play

class _World:
    def __init__(self, scenario: dict, home: Path, rng: random.Random, short: bool) -> None:
        cfg, self.home = scenario["cfg"], home
        paths = Paths(home=home, config_dir=home / "config", data_dir=home, db_path=home / "t.db",
                      prompts_dir=REPO / "prompts", secrets_file=home / "none")
        secrets = {"K": "k"} | ({"CALENDAR_ICS_URL": "https://cal.example/s.ics"} if cfg["calendar"] else {})
        self.cfg = AppConfig(paths=paths, settings=Settings(timezone=cfg["timezone"], inbox=InboxCfg(**cfg["inbox"])),
                             llm=LLMConfig(**LLM, tasks={t: {"chain": ["p"]} for t in cfg["tasks"]}),
                             policy=PolicyCfg(**cfg["policy"]), secrets=Secrets(secrets))
        self.clock, self.chat, self.gmail = FakeClock(NOW), _Chat(), _Gmail()
        self.conn = open_db(home / "t.db", self.clock)
        self.kb = KB if cfg["kb"] else None
        self.model, self.mails = _Model(rng, short), []
        llm = self.cfg.llm.model_copy(update={"pii_values": KB.pii_values()})
        self.router = Router(self.conn, self.clock, llm, self.cfg.secrets, self.model, PromptStore(paths.prompts_dir),
                             sleep=lambda s: None) if cfg["llm"] else None
        self.queue = Queue(self.conn, self.clock, self.cfg.settings.queue)

    def _today(self) -> None:
        _Day.fixed = self.clock.now().astimezone(ZoneInfo(self.cfg.settings.timezone)).date()

    def play(self, step: list) -> dict:
        """The answer to one step and what left the house."""
        self._today()
        self.chat.sent, self.model.answers, self.model.prompts = [], [], []
        self.gmail.drafts, self.mails[:] = [], []
        try:
            answer = getattr(self, f"_{step[0]}")(*step[1:])
        except Exception as e:
            if type(e).__name__ in ("AttributeError", "NameError") and self.kb:
                raise                   # a mistake in this file
            answer = {"error": True}
        out = {"answer": answer, "sent": self.chat.sent, "llm": self.model.answers, "prompts": self.model.prompts,
               "drafts": self.gmail.drafts, "mails": self.mails[:]}
        return json.loads(json.dumps({k: v for k, v in out.items() if k == "answer" or v}))

    def _args(self) -> tuple:
        return self.conn, self.clock, self.cfg, self.kb, self.router, self.chat, self.queue

    def _collector(self) -> Collector:
        return Collector(self.conn, self.clock, self.cfg, None, self.chat)      # type: ignore[arg-type]

    def _conv(self, rowid: int) -> sqlite3.Row | None:
        return self.conn.execute("SELECT * FROM conversations WHERE rowid = ?", (rowid,)).fetchone()

    def _mail(self, *mails: list) -> dict:
        for folder, raw, thread in mails:
            self.gmail.boxes[folder].append((raw.encode(), thread))
        return vars(inbox.run(*self._args(), lambda: self.gmail, collector=self._collector()))

    def _run(self) -> dict:
        return vars(inbox.run(*self._args(), None, collector=self._collector()))

    def _message(self, m: dict) -> bool:
        owner = inbox.owner_addresses(self.cfg, self.kb)
        return inbox.store(self.conn, self.clock, self.cfg, InMessage(**m), owner=owner, force=True)

    def _process(self, limit: int) -> dict:
        return vars(inbox.process(*self._args(), limit=limit))

    def _whatsapp(self, raw: str) -> str:
        return inbox.whatsapp_inbound(self.conn, self.clock, self.cfg, self.queue, raw)

    def _tap(self, action: str, rowid: int) -> str:
        return inbox.message_decision(self.conn, self.clock, self.queue, action, rowid, self.cfg)

    def _buttons(self, rowid: int) -> list:
        return inbox.card_buttons(self.conn, self._conv(rowid)["id"])

    def _fill(self, text: str) -> list:
        return [inbox.fill_pending(self.conn, self.clock), *inbox.fill_next(self.conn, self.clock, text)]

    def _redraft(self, rowid: int) -> bool:
        conv = self._conv(rowid)
        return inbox.redraft(*self._args(), conv["id"] if conv else "gone")

    def _task(self, rowid: int, broken: bool) -> None:
        conv = self._conv(rowid)
        n = json.loads(conv["data_json"])["draft"]["n"]
        self.gmail.broken = broken
        payload = {"conv_id": conv["id"], "key": f"draft:{conv['id']}:{n}"}
        ctx = SimpleNamespace(conn=self.conn, clock=self.clock, cfg=self.cfg, notifier=self.chat,
                              side_effects=control.SideEffects(self.conn, self.clock), guard=self._guard,
                              services={"kb": lambda: self.kb, "mailbox": lambda: self.gmail})
        handlers.inbox_draft(SimpleNamespace(payload=payload), ctx)     # type: ignore[arg-type]

    def _guard(self) -> None:
        control.ensure_not_paused(self.conn)

    def _send(self, app_id: str, end: str) -> str:
        def connect():
            if end == "down":
                raise type("not sent", (Exception,), {})("offline")
            return _Smtp(end, self.mails)

        return email_apply.send(self.conn, self.clock, KB, self.chat, connect,
                                control.SideEffects(self.conn, self.clock), app_id, "alex@example.com", self._guard)

    def _advance(self, seconds: int) -> None:
        self.clock.advance(seconds)

    def _pause(self, on: bool) -> None:
        control.set_flag(self.conn, self.clock, control.PAUSED, "1" if on else "0")

    def _clean(self) -> list:
        return list(inbox.clean_approvals(self.conn))


def _next(rng: random.Random, w: _World, writer: _Writer) -> list:
    """The next step. It may depend on what happened so far, the file holds it as it was played."""
    pick, now = rng.choice, w.clock.now()
    convs = w.conn.execute("SELECT rowid, * FROM conversations").fetchall()
    ready = [c for c in convs if c["state"] == "draft_ready"]
    approved = [c for c in convs if c["state"] == "approved"]
    kind = pick(["mail"] * 5 + ["message"] * 2 + ["tap"] * 6 + ["own"] * 3 + ["task"] * 2 + ["fill"] * 2
                + ["advance"] * 3 + ["process", "process", "whatsapp", "redraft", "redraft", "send", "send", "run",
                                         "pause", "buttons"])
    rowid = pick([c["rowid"] for c in (ready or convs)] * 6 + [99]) if convs else 99
    mailed = [f"app:{i}" for i, j in enumerate(writer.jobs, 1) if j["source"] == "hn"]
    if not (mailed if kind == "send" else convs or kind not in ("tap", "redraft", "buttons", "task", "own")):
        kind = "mail"
    if approved and rng.random() < 0.4:
        kind, rowid = pick(["own", "task"]), pick(approved)["rowid"]
    elif ready and rng.random() < 0.35:             # what the owner would do next
        conv = pick(ready)
        draft = json.loads(conv["data_json"])["draft"]
        return ["tap", "save" if draft.get("last_answer") else "fill" if draft["placeholders"] else "ok", conv["rowid"]]
    triaged = [c for c in convs if c["state"] == "triaged"]
    if triaged and rng.random() < 0.4:
        kind, rowid = "redraft", pick(triaged)["rowid"]
    if inbox.fill_pending(w.conn, w.clock) and rng.random() < 0.7:
        kind = "fill"
    if kind == "own":
        conv = w._conv(rowid)
        if conv is None:
            kind = "mail"
        else:
            draft = (json.loads(conv["data_json"]).get("draft") or {}).get("text") or "Hello, I will answer later."
            sql = "SELECT thread_key FROM messages WHERE conversation_id = ?"
            thread = w.conn.execute(sql, (conv["id"],)).fetchone()
            if conv["channel"] == "gmail":
                return ["mail", writer.own(draft, thread and thread[0], now)]
            return ["message", writer.message(now) | {"channel": conv["channel"], "thread_key": thread and thread[0],
                                                      "direction": "out", "text": draft}]
    if kind == "mail":
        return ["mail", *(writer.mail(now) for _ in range(pick([1, 1, 2, 3])))]
    if kind == "whatsapp":
        job = pick(writer.jobs)
        return [kind, writer._fill(pick(WHATSAPP), job).replace("{b}", writer.body(job))]
    return {"message": lambda: [kind, writer.message(now)], "process": lambda: [kind, pick([1, 50])],
            "run": lambda: [kind],
            "tap": lambda: [kind, pick(["ok", "ok", "ok", "redo", "fill", "fill", "fill", "save", "no", "odd"]), rowid],
            "fill": lambda: [kind, pick(OWN_WORDS)], "redraft": lambda: [kind, rowid], "buttons": lambda: [kind, rowid],
            "task": lambda: [kind, rowid, rng.random() < 0.3],
            "send": lambda: [kind, pick([*mailed * 5, "app:1"]), pick(["ok", "ok", "down", "Unknown", "NotSent"])],
            "advance": lambda: [kind, pick([1, 60, 650, 3600, 40000, 86400, 400000])],
            "pause": lambda: [kind, rng.random() < 0.3]}[kind]()


def _transport(kind: str | None) -> httpx.MockTransport:
    return httpx.MockTransport(lambda r: httpx.Response(200, text=ICS) if kind == "busy" else httpx.Response(404))


def _load(conn: sqlite3.Connection, db: dict[str, list[dict]]) -> None:
    for table, rows in db.items():
        for row in rows:
            values = [json.dumps(v, ensure_ascii=False) if isinstance(v, dict) else v for v in row.values()]
            conn.execute(f"INSERT INTO {table} ({', '.join(row)}) VALUES ({', '.join('?' * len(row))})", values)


def _cell(name: str, value):
    return json.loads(value) if name.endswith("_json") else value


def _scenario(seed: str, short: bool) -> dict:
    rng = random.Random(seed)
    scenario = {"cfg": _config(rng), "db": _tables(rng), "steps": []}
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp, _calendar():
        home = Path(tmp)
        shutil.copytree(KB_DIR, home / "kb")
        (home / "cv.pdf").write_bytes(b"%PDF-1.4 made up")
        (home / "letter.txt").write_bytes("I would like to join.\r\nС уважением\n".encode())
        w = _World(scenario, home, rng, short)
        cal._cache.clear()
        try:
            _load(w.conn, json.loads(json.dumps(scenario["db"]).replace("@home", home.as_posix())))
            writer = _Writer(rng, scenario["db"]["jobs"])
            with mock.patch.object(cal, "TRANSPORT", _transport(scenario["cfg"]["calendar"])):
                for _ in range(rng.randrange(8, 20)):
                    step = json.loads(json.dumps(_next(rng, w, writer)))
                    scenario["steps"].append({"step": step} | w.play(step))
            scenario["left"] = {table: [{k: _cell(k, v) for k, v in dict(row).items()} for row in w.conn.execute(sql)]
                                for table, sql in TABLES.items()}
            scenario["left"]["answers"] = (home / "kb" / "answers.yaml").read_text(encoding="utf-8").splitlines()[17:]
        finally:
            w.conn.close()
        return json.loads(json.dumps(scenario).replace(home.as_posix(), "@home"))


# --- the parts that need no database

def _question_cases(rng: random.Random, n: int) -> list:
    asks = [q for s in SENTENCES for q in s.replace("{c}", "Acme").replace("{t}", "SRE").split("\n") if "?" in q]
    out = []
    for _ in range(n):
        policy, country = _config(rng)["policy"], rng.choice(["DE", "KZ", "kz", None, ""])
        questions, lang = rng.sample(asks, rng.randrange(1, 5)), rng.choice(["ru", "en"])
        fixed, holes, topics, keep = reply.answers_for(questions, KB, PolicyCfg(**policy), job_country=country,
                                                       lang=lang)
        out.append([questions, policy, country, lang, [fixed, holes, sorted(topics), keep]])
    return out


def _clean_cases(rng: random.Random, n: int) -> list:
    """Pairs around the border of «unedited»: 3 characters in 100, and the rule for 200 characters and more."""
    out = [["", ""], ["", "x"], ["Hi", "hi "], ["Hello Jane,\nThanks!", "Hello  Jane, thanks!"],
           ["Hi [[ВПИШИ: x]]", "Hi 5"], ["Hello Jane, I can talk on Monday.", "Hello Jane, Tuesday is better for me."]]
    for _ in range(n):
        words = " ".join(rng.choice(REPLIES[:6] + SENTENCES[:-1]) for _ in range(rng.randrange(1, 9))).split()
        new = list(" ".join(words))
        for _ in range(rng.randrange(1 + len(new) // 25)):
            at = rng.randrange(len(new))
            new[at:at + rng.choice([0, 1, 1, 3])] = rng.choice(["", "x", "е", " the ", new[at].upper()])
        if rng.random() < 0.15:
            cut = rng.randrange(len(new))
            new = new[cut:] + new[:cut]
        out.append([" ".join(words), "".join(new)])
    return [[a, b, inbox._clean(a, b)] for a, b in out]


NAMES = ["Jane Recruiter", "Acme Talent Team", "no-reply", "", " ", '"Lee, Ann"', "(HR) Ann", "Мария", "Teamster Bob",
         "Bob <x>", "recruiting", "Recruiter Ann", "a@b.example", "no reply", "O'Neil", "Career Hiring"]


def build(cases: int = 250) -> dict:
    rng = random.Random(SEED)
    return {
        "names": [[n, reply._first_name(n)] for n in NAMES],
        "langs": [[s, reply.lang_of(s)] for s in [*SENTENCES[:-1], *REPLIES[:3], "", "ёж it", "İзi"]],
        "questions": _question_cases(rng, cases // 10),
        "clean": _clean_cases(rng, cases // 10),
        "scenarios": [_scenario(f"{SEED}-{i}", cases <= 250) for i in range(max(cases // 30, 1))],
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
