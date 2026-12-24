"""S7: interview slots from iCal, invitations and reminders, WhatsApp via the bot, filling
placeholders from Telegram, kb extract checks, the daily LLM ping."""
import hashlib
import re
import shutil
from datetime import UTC, datetime, timedelta
from pathlib import Path
from urllib.parse import urlsplit
from zoneinfo import ZoneInfo

import httpx
import pytest

from jobpipe.adapters.inbox.mail import parse_email
from jobpipe.adapters.notifier.telegram import RecordingNotifier
from jobpipe.adapters.storage.db import open_db
from jobpipe.config.settings import PolicyCfg, Secrets
from jobpipe.services import calendar as cal
from jobpipe.services import inbox as ib
from jobpipe.services import kb as kbmod
from jobpipe.services import kb_extract as kx
from jobpipe.services import reply as rp
from jobpipe.services import selfcheck
from jobpipe.services.llm_router import LLMUnavailable
from jobpipe.services.prompts import PromptError
from jobpipe.services.queue import Queue
from jobpipe.workers.handlers import HANDLERS
from jobpipe.workers.runner import Runner

from .conftest import REPO
from .test_inbox_flow import KB, FakeMailbox, add_app, run

MAIL = REPO / "tests" / "fixtures" / "mail"
ICS = (MAIL / "busy.ics").read_text(encoding="utf-8")
NOW = datetime(2026, 11, 26, 6, 0, tzinfo=UTC)          # Thu 11:00 Almaty, the conftest clock


def test_parse_ics_handles_utc_tzid_all_day_and_cancelled():
    ev = {e.uid: e for e in cal.parse_ics(ICS)}
    assert set(ev) == {"busy-1", "busy-2", "busy-3"}
    assert ev["busy-2"].start == datetime(2026, 11, 30, 5, 0, tzinfo=UTC)        # 10:00 Almaty
    assert ev["busy-3"].start == datetime(2026, 11, 30, 19, 0, tzinfo=UTC)       # local midnight


def test_free_slots_skip_busy_days_weekends_and_lead_time():
    slots = cal.free_slots(cal.parse_ics(ICS), NOW)
    # Fri 27: busy 09-14 Almaty -> 14:00; Mon 30 busy all day; Tue 1 holiday; Wed 2 and Thu 3: 10:00
    assert slots == [datetime(2026, 11, 27, 9, 0, tzinfo=UTC), datetime(2026, 12, 2, 5, 0, tzinfo=UTC),
                     datetime(2026, 12, 3, 5, 0, tzinfo=UTC)]
    lines = cal.format_slots(slots[:1], own_tz="Asia/Almaty", their_country="DE", lang="en")
    assert lines == ["Fri 27 Nov 10:00 (Berlin) / 14:00–15:00 Almaty"]
    assert cal.format_slots(slots[:1], own_tz="Asia/Almaty", their_country=None, lang="ru") == [
        "Fri 27 Nov 14:00–15:00 Алматы (UTC+05)"]


def test_booking_links_and_load_busy_with_mock_transport():
    assert cal.booking_links("Pick a time: https://calendly.com/acme/30min.") == ["https://calendly.com/acme/30min"]
    cal.TRANSPORT = httpx.MockTransport(lambda req: httpx.Response(200, text=ICS))
    cal._cache.clear()
    try:
        assert len(cal.load_busy("https://cal.example/secret.ics", "Asia/Almaty", NOW)) == 3
        cal.TRANSPORT = httpx.MockTransport(lambda req: httpx.Response(404))
        cal._cache.clear()
        assert cal.load_busy("https://cal.example/secret.ics", "Asia/Almaty", NOW) is None   # placeholder stays
        assert cal.load_busy(None, "Asia/Almaty", NOW) is None
    finally:
        cal.TRANSPORT = None
        cal._cache.clear()


def test_reply_uses_calendar_slots_instead_of_the_placeholder():
    inv = parse_email((MAIL / "invite_ru.eml").read_bytes())
    d = rp.build(KB, PolicyCfg(), None, message=inv.text, subject=inv.subject, to_name="Мария", category="invite",
                 questions=[], topics=set(), company="Gamma", job_title="Backend Developer", job_country="KZ",
                 slots=["Пт 27 ноя 14:00–15:00 Алматы"])
    assert rp.SLOT_HOLE not in d.text and d.placeholders == [] and d.ok
    assert "Мне удобно в любое из этих окон:\n- Пт 27 ноя 14:00–15:00 Алматы" in d.text


@pytest.fixture
def env(app_cfg, clock):
    conn = open_db(app_cfg.paths.db_path, clock)
    app, _ = add_app(conn, clock, "Acme", "C++ Engineer")
    yield conn, app, FakeMailbox(), RecordingNotifier(), Queue(conn, clock, app_cfg.settings.queue)
    conn.close()


def test_calendar_invite_records_interview_and_reminds_once(env, app_cfg, clock):
    conn, app, mb, n, q = env
    mb.add("inbox", "invite_ics.eml", "T1")
    run(conn, clock, app_cfg, mb, n, q)
    assert conn.execute("SELECT state FROM applications WHERE id = ?", (app,)).fetchone()[0] == "interview"
    invite = next(m for m in n.messages if "📅" in m)
    links = [urlsplit(u).hostname for u in re.findall(r"https://\S+", invite)]
    assert "14:00 (Алматы)" in invite and any(h == "meet.google.com" for h in links)
    clock.advance(4 * 86400 + 4 * 3600)                   # Nov 30 10:00 UTC: 23 h before
    assert ib.remind(conn, clock, app_cfg, n) == 1 and "завтра" in n.messages[-1]
    assert ib.remind(conn, clock, app_cfg, n) == 0
    clock.advance(22 * 3600 + 15 * 60)                    # 45 min before
    assert ib.remind(conn, clock, app_cfg, n) == 1 and "через час" in n.messages[-1]
    assert "C++ Engineer" in n.messages[-1]
    clock.advance(2 * 3600)
    assert ib.remind(conn, clock, app_cfg, n) == 0


def test_invite_draft_carries_slots_and_booking_link(env, app_cfg, clock):
    conn, _app, mb, n, q = env
    app_cfg.secrets = Secrets({"CALENDAR_ICS_URL": "https://cal.example/s.ics"})
    cal.TRANSPORT = httpx.MockTransport(lambda req: httpx.Response(200, text=ICS))
    cal._cache.clear()
    try:
        m = (b"From: Jane <jane@acme.example>\r\nTo: alex@example.com\r\nSubject: Acme C++ Engineer\r\n"
             b"Message-ID: <i2@acme.example>\r\nDate: Thu, 26 Nov 2026 06:00:00 +0000\r\n\r\n"
             b"We would like to invite you to an interview. Or book here: https://calendly.com/acme/45\r\n")
        mb.add("inbox", m, "T2")
        run(conn, clock, app_cfg, mb, n, q)
    finally:
        cal.TRANSPORT = None
        cal._cache.clear()
    card = next(x for x, b in zip(n.messages, n.buttons, strict=True) if b)
    assert "I am available at any of these times:" in card and "(Berlin)" in card
    assert "📅 Ссылка для записи" in card and "calendly.com/acme/45" in card
    assert rp.SLOT_HOLE not in card


def test_whatsapp_via_bot_to_wa_me_link(env, app_cfg, clock):
    conn, app, _mb, n, q = env
    assert "Формат" in ib.whatsapp_inbound(conn, clock, app_cfg, q, "+7 701 123 45 67")
    raw = "+7 701 123 45 67 Olga\nHi! Acme here about the C++ Engineer role. What is your notice period?"
    assert "Принял" in ib.whatsapp_inbound(conn, clock, app_cfg, q, raw)
    assert "уже было" in ib.whatsapp_inbound(conn, clock, app_cfg, q, raw)
    Runner(conn, clock, app_cfg, HANDLERS, n, services={"kb": lambda: KB, "router": lambda: None,
                                                       "mailbox": None}).run(max_seconds=5)
    conv = conn.execute("SELECT rowid, id, application_id, channel FROM conversations").fetchone()
    assert conv["channel"] == "whatsapp" and conv["application_id"] == app      # linked by company name
    buttons = next(b for b in n.buttons if b)
    assert buttons[0][0][0] == "💬 Ссылка для WhatsApp"
    out = ib.message_decision(conn, clock, q, "ok", conv["rowid"])
    assert "https://wa.me/77011234567?text=" in out and "Two%20weeks" in out
    assert conn.execute("SELECT state FROM conversations").fetchone()[0] == "waiting"
    assert conn.execute("SELECT state FROM applications WHERE id = ?", (app,)).fetchone()[0] == "screening"


def test_fill_placeholder_from_telegram(env, app_cfg, clock):
    conn, _app, mb, n, q = env
    mb.add("inbox", "screening.eml", "T3")
    run(conn, clock, app_cfg, mb, n, q)
    conv = conn.execute("SELECT rowid, id FROM conversations").fetchone()
    buttons = next(b for b in n.buttons if b)
    assert any(d == f"m:fill:{conv['rowid']}" for row in buttons for _, d in row)
    values = {"зарплатные ожидания": "5000 EUR gross per month.", "удобное время": "Tuesday afternoon works."}
    text = ""
    while "Всё заполнено" not in text:
        prompt = ib.message_decision(conn, clock, q, "fill", conv["rowid"])
        assert ib.fill_pending(conn, clock)
        value = next(v for k, v in values.items() if k in prompt)
        text, buttons = ib.fill_next(conn, clock, value)
    assert "5000 EUR gross per month." in text and not ib.fill_pending(conn, clock)
    assert not any(d.startswith("m:fill") for row in buttons for _, d in row)
    ib.message_decision(conn, clock, q, "ok", conv["rowid"])
    Runner(conn, clock, app_cfg, HANDLERS, n, services={"kb": lambda: KB, "router": lambda: None,
                                                       "mailbox": lambda: mb}).run(max_seconds=5)
    assert b"5000 EUR gross per month." in mb.drafts[0]


CV = """Alex Example
Software Engineer (C++), SearchCo, 2023-07 - present
- Cut p99 latency of the ranking service by 35% with a new allocator (C++, Linux)
- Built an incremental indexer for 2 billion documents per day (Kafka)
"""


def test_kb_extract_keeps_only_quoted_facts(tmp_path):
    q = "Cut p99 latency of the ranking service by 35% with a new allocator (C++, Linux)"
    out = kx.Extracted.model_validate({
        "roles": [{"id": "searchco", "employer": "SearchCo", "title": "Software Engineer (C++)", "start": "2023-07"},
                  {"id": "ghost", "employer": "Google", "title": "SWE", "start": "2020-01"}],
        "facts": [
            {"id": "lat", "role": "searchco", "statement": "Cut p99 ranking latency by 35%", "tech": ["C++"],
             "quote": q},
            {"id": "lat2", "role": "searchco", "statement": "Cut p99 ranking latency by 50%", "quote": q},
            {"id": "rust", "statement": "Wrote Rust services", "tech": ["Rust"], "quote": "Built an incremental"},
            {"id": "inv", "statement": "Led a team of 10", "quote": "Led a team of 10 engineers"},
        ]})
    res = kx.check(out, CV)
    assert [r.id for r in res.roles] == ["searchco"] and [f.id for f in res.facts] == ["lat"]
    assert len(res.dropped) == 4 and any("50" in d for d in res.dropped)
    path = kx.write_draft(res, tmp_path)
    text = path.read_text(encoding="utf-8")
    assert path.name == "facts.draft.yaml" and "Cut p99 ranking latency by 35%" in text and "# DRAFT" in text


def test_every_provider_is_pinged_once_a_day_and_a_dead_one_is_told_about(app_cfg, clock, monkeypatch):
    from jobpipe.adapters.notifier.telegram import RecordingNotifier
    from jobpipe.config.settings import LLMConfig, LLMModel, LLMProvider, LLMTask

    def provider(env, **kw):
        return LLMProvider(base_url="https://x.example", key_env=env, models=[LLMModel(id="m")], **kw)

    conn = open_db(app_cfg.paths.db_path, clock)
    app_cfg.llm = LLMConfig(providers={"a": provider("A"), "b": provider("B"), "off": provider("A", enabled=False),
                                       "nokey": provider("NONE")}, tasks={"ping": LLMTask(chain=["a"])})
    app_cfg.secrets = Secrets({"A": "k", "B": "k"})
    calls, down, n = [], {}, RecordingNotifier()

    class Router:
        def complete(self, task, variables, chain=None):
            calls.append(chain[0])
            if chain[0] in down:
                raise LLMUnavailable(task, [down[chain[0]]])

    def llm():
        return {c.name: c.ok for c in selfcheck.run(conn, clock, app_cfg, n, router_factory=Router)
                if c.name.startswith("llm")}

    down["b"] = "b/m: HTTP 401: no such key"
    assert llm() == {"llm": True, "llm.a": True, "llm.b": True} and calls == ["a", "b"]       # once is a hiccup
    assert llm() == {"llm": True, "llm.a": True, "llm.b": False} and calls == ["a", "b", "b"]  # a answered today
    assert [m for m in n.messages if "llm" in m] == [
        "🚨 selfcheck: llm.b — b did not answer 2 pings in a row (see /status)"]
    down["b"] = "b/m: skipped (cooldown until later)"
    assert not llm()["llm.b"]                                    # we did not ask: neither better nor worse
    down.clear()
    assert all(llm().values()) and "llm.b снова в порядке" in n.messages[-1]
    clock.advance(86400)
    down.update(a="a/m: timeout", b="b/m: timeout")
    before = len(n.messages)
    assert llm() == {"llm": False}
    assert len([m for m in n.messages[before:] if "llm" in m]) == 1                           # one alert, not three
    clock.advance(86400)
    monkeypatch.setattr(Router, "complete", lambda *a, **kw: (_ for _ in ()).throw(PromptError("no prompt ping.v1")))
    checks = {c.name: c.ok for c in selfcheck.run(conn, clock, app_cfg, n, router_factory=Router)}
    assert not checks["llm"] and "database" in checks            # the other checks are still reported


def _calendar(*events: str) -> str:
    return "BEGIN:VCALENDAR\n" + "".join(f"BEGIN:VEVENT\n{e}\nEND:VEVENT\n" for e in events) + "END:VCALENDAR\n"


@pytest.mark.parametrize("start, rule, expected", [
    ("DTSTART;TZID=Asia/Almaty:20260105T100000", "FREQ=WEEKLY;BYDAY=MO,TH", ["11-26", "11-30", "12-03", "12-07"]),
    ("DTSTART;TZID=Asia/Almaty:20261126T100000", "FREQ=WEEKLY;INTERVAL=2", ["11-26"]),
    ("DTSTART;TZID=Asia/Almaty:20261120T100000", "FREQ=DAILY;COUNT=8", ["11-26", "11-27"]),
    ("DTSTART;TZID=Asia/Almaty:20261120T100000", "FREQ=DAILY;UNTIL=20261128T000000Z", ["11-26", "11-27"]),
    ("DTSTART;TZID=Asia/Almaty:20261120T100000", "FREQ=DAILY;UNTIL=20261128", ["11-26", "11-27", "11-28"]),
    ("DTSTART;TZID=Asia/Almaty:20261002T100000", "FREQ=MONTHLY;BYDAY=1FR", ["12-04"]),
    ("DTSTART;TZID=Asia/Almaty:20261030T100000", "FREQ=MONTHLY;BYDAY=-1MO", ["11-30"]),
    ("DTSTART;TZID=Asia/Almaty:20261031T100000", "FREQ=MONTHLY;BYMONTHDAY=-1", ["11-30"]),
    ("DTSTART;TZID=Asia/Almaty:20261001T100000", "FREQ=MONTHLY", ["12-01"]),
    ("DTSTART;TZID=Asia/Almaty:20201205T100000", "FREQ=YEARLY;BYMONTH=12", ["12-05"]),
])
def test_recurring_events_are_busy_every_time(start, rule, expected):
    ics = _calendar(f"UID:r\n{start}\nDTEND{start[7:-6]}110000\nRRULE:{rule}")
    events = cal.busy_times(ics, "Asia/Almaty", NOW - timedelta(hours=12), NOW + timedelta(days=12))
    assert [f"{e.start.astimezone(ZoneInfo('Asia/Almaty')):%m-%d}" for e in events] == expected
    assert all(e.end - e.start == timedelta(hours=1) for e in events)


def test_recurring_event_keeps_its_hour_over_a_clock_change_and_its_exceptions():
    tz = "TZID=Europe/Berlin"
    ics = _calendar(f"UID:s\nDTSTART;{tz}:20261019T100000\nDTEND;{tz}:20261019T103000\nRRULE:FREQ=WEEKLY\n"
                    f"EXDATE;{tz}:20261102T100000",
                    f"UID:s\nRECURRENCE-ID;{tz}:20261109T100000\nDTSTART;{tz}:20261110T150000\n"
                    f"DTEND;{tz}:20261110T153000",
                    f"UID:odd\nDTSTART;{tz}:20261019T080000\nRRULE:FREQ=WEEKLY;BYSETPOS=1")
    since = datetime(2026, 10, 18, tzinfo=UTC)
    events = cal.busy_times(ics, "Asia/Almaty", since, since + timedelta(days=31))
    assert sorted(f"{e.start:%m-%d %H:%M}" for e in events if e.uid == "s") == [
        "10-19 08:00", "10-26 09:00", "11-10 14:00", "11-16 09:00"]
    assert len([e for e in events if e.uid == "odd"]) == 1       # an unknown rule: the first occurrence, as before


def test_a_cancelled_occurrence_is_free_and_a_cancelled_event_is_no_event():
    ics = _calendar("UID:s\nDTSTART:20261019T100000Z\nDTEND:20261019T103000Z\nRRULE:FREQ=DAILY;COUNT=3",
                    "UID:s\nRECURRENCE-ID:20261020T100000Z\nDTSTART:20261020T100000Z\nSTATUS:CANCELLED",
                    "UID:gone\nDTSTART:20261021T100000Z\nSTATUS:CANCELLED")
    since = datetime(2026, 10, 18, tzinfo=UTC)
    assert [f"{e.start:%d %H}" for e in cal.busy_times(ics, "Asia/Almaty", since, since + timedelta(days=9))] == [
        "19 10", "21 10"]
    assert [e.uid for e in cal.parse_ics(ics)] == ["s"]


def test_a_filled_answer_can_be_kept_for_next_time(env, app_cfg, clock):
    conn, _app, mb, n, q = env
    kb_dir = Path(app_cfg.paths.home) / "kb"
    shutil.copytree(REPO / "config.example" / "kb", kb_dir, dirs_exist_ok=True)
    mail = (b"From: Jane <jane@acme.example>\r\nTo: alex@example.com\r\nSubject: Acme C++ Engineer\r\n"
            b"Message-ID: <k1@acme.example>\r\nDate: Thu, 26 Nov 2026 06:00:00 +0000\r\n\r\n"
            b"Why are you leaving your current job?\r\n")
    mb.add("inbox", mail, "T9")
    run(conn, clock, app_cfg, mb, n, q)
    rowid = conn.execute("SELECT rowid FROM conversations").fetchone()[0]
    decide = lambda action: ib.message_decision(conn, clock, q, action, rowid, app_cfg)    # noqa: E731
    assert decide("save") == "Запоминать нечего."
    assert "причина ухода" in decide("fill")
    _, buttons = ib.fill_next(conn, clock, "I want to work closer to the hardware.")
    assert any(d == f"m:save:{rowid}" for row in buttons for _, d in row)
    assert "💾 Запомнил" in decide("save") and decide("save") == "Запоминать нечего."
    kept = kbmod.load(kb_dir).answer_for("Why are you leaving your current job?")
    assert kept.answer == "I want to work closer to the hardware."
    assert conn.execute("SELECT state FROM conversations").fetchone()[0] == "draft_ready"     # the draft still waits


def test_slots_prefer_the_recruiters_working_hours():
    berlin = cal.free_slots(cal.parse_ics(ICS), NOW, their_tz="Europe/Berlin")
    from zoneinfo import ZoneInfo

    assert all(9 <= s.astimezone(ZoneInfo("Europe/Berlin")).hour <= 17 for s in berlin)
    assert berlin[1] == datetime(2026, 12, 2, 8, 0, tzinfo=UTC)          # 13:00 Almaty = 09:00 Berlin


def test_fill_request_expires(env, app_cfg, clock):
    conn, _app, mb, n, q = env
    mb.add("inbox", "screening.eml", "T3")
    run(conn, clock, app_cfg, mb, n, q)
    rowid = conn.execute("SELECT rowid FROM conversations").fetchone()[0]
    ib.message_decision(conn, clock, q, "fill", rowid)
    assert ib.fill_pending(conn, clock)
    clock.advance(11 * 60)
    assert not ib.fill_pending(conn, clock)
    assert "истёк" in ib.fill_next(conn, clock, "late text")[0]


def test_overlapping_reminder_runs_send_once(env, app_cfg, clock):
    conn, _app, mb, n, q = env
    mb.add("inbox", "invite_ics.eml", "T1")
    run(conn, clock, app_cfg, mb, n, q)
    clock.advance(4 * 86400 + 4 * 3600)
    conv = conn.execute("SELECT id, data_json FROM conversations").fetchone()
    stale = conv["data_json"]                                        # a second run read the row before the first
    assert ib.remind(conn, clock, app_cfg, n) == 1
    conn.execute("UPDATE conversations SET data_json = ? WHERE id = ?", (stale, conv["id"]))
    assert ib.remind(conn, clock, app_cfg, n) == 0                   # the key holds


def test_reminder_due_during_a_pause_goes_out_after_resume(env, app_cfg, clock):
    from jobpipe.services import control

    conn, _app, mb, n, q = env
    mb.add("inbox", "invite_ics.eml", "T1")
    run(conn, clock, app_cfg, mb, n, q)
    clock.advance(4 * 86400 + 4 * 3600)                   # 23 h before the interview
    control.set_flag(conn, clock, control.PAUSED, "1")
    assert ib.remind(conn, clock, app_cfg, n) == 0        # paused: nothing sent...
    control.set_flag(conn, clock, control.PAUSED, "0")
    assert ib.remind(conn, clock, app_cfg, n) == 1        # ...and not lost
    assert ib.remind(conn, clock, app_cfg, n) == 0


def test_kb_extract_never_sends_or_stores_contact_details(tmp_path):
    cv = "Alex Example, alex@example.com, +0 000 000 0000\n- Cut p99 latency by 35% (C++)\n"
    seen = {}

    class Router:
        def complete(self, task, variables, schema=None, personal=False):
            seen["cv"] = variables["cv"]
            line = next(x for x in variables["cv"].splitlines() if "p99" in x)
            data = kx.Extracted.model_validate({"facts": [
                {"id": "f", "statement": "Cut p99 latency by 35%", "tech": ["C++"], "quote": line}]})
            return type("C", (), {"data": data})()

    res = kx.extract(Router(), cv, KB.pii_values())
    assert "alex@example.com" not in seen["cv"] and "Alex Example" not in seen["cv"]
    text = kx.write_draft(res, tmp_path).read_text(encoding="utf-8")
    assert "alex@example.com" not in text and [f.id for f in res.facts] == ["f"]


@pytest.mark.parametrize("zone, utc_hour", [
    ("W. Europe Standard Time", 9), ('"Eastern Standard Time"', 15), ("/example.org/Europe/Berlin", 9),
    ("Europe/Berlin", 9), ("/x/../../etc", 5), ("Nowhere Time", 5)])
def test_an_event_is_read_in_the_zone_it_names(zone, utc_hour):
    event, = cal.parse_ics(_calendar(f"UID:z\nDTSTART;TZID={zone}:20261201T100000"))
    assert event.start == datetime(2026, 12, 1, utc_hour, 0, tzinfo=UTC)


def test_a_mail_without_an_id_gets_the_same_one_every_time():
    raw = b"From: a@acme.example\r\nSubject: Hi\r\n\r\nHello\r\n"
    assert parse_email(raw).ext_id == f"<no-id-{hashlib.sha1(raw).hexdigest()[:8]}@jobpipe>"


def test_gmail_is_reached_only_with_a_checked_certificate(monkeypatch):
    import imaplib
    import smtplib
    import ssl

    from jobpipe.adapters.inbox import gmail_imap, smtp

    contexts = []

    class Seen(Exception):
        pass

    def imap(host, port, timeout, ssl_context):
        contexts.append(ssl_context)
        raise Seen

    def smtps(self, host, port, timeout, context):
        contexts.append(context)
        raise Seen

    monkeypatch.setattr(imaplib, "IMAP4_SSL", imap)
    monkeypatch.setattr(smtplib.SMTP_SSL, "__init__", smtps)
    for connect in (lambda: gmail_imap.GmailImap("u", "p").__enter__(), lambda: smtp.gmail_smtp("u", "p")):
        with pytest.raises(Seen):
            connect()
    assert [(c.verify_mode, c.check_hostname) for c in contexts] == [(ssl.CERT_REQUIRED, True)] * 2


def test_an_odd_goodbye_does_not_undo_a_sent_mail(monkeypatch):
    from jobpipe.adapters.inbox import smtp

    conn = object.__new__(smtp._Gmail)
    monkeypatch.setattr(smtp._Gmail, "docmd", lambda self, cmd: (421, b"busy"), raising=False)
    monkeypatch.setattr(smtp._Gmail, "close", lambda self: None)
    with conn:
        pass
