"""Companies where a hiring process is already going on (ADR 0054): no cold applications there, and the people who wrote
get an answer the same day.

  protect_live  a screening, interview or offer puts the company into the protected pool for PROTECT_DAYS, and the
                applications chosen automatically there and not sent yet are withdrawn
  remind_replies  once a day from REMIND_HOUR local time: one message with everybody who still waits for an answer
"""
from __future__ import annotations

import json
import sqlite3
from datetime import UTC, datetime, timedelta
from zoneinfo import ZoneInfo

from ..clock import Clock, iso
from ..config.settings import AppConfig, ProtectedEntry
from ..ports.notifier import Notifier
from . import control
from . import protected as prot
from .app_data import ApplicationData
from .events import record_event, transition
from .text import norm_company

PROTECT_DAYS = 60
REMIND_HOUR, REMIND_FLAG = 17, "inbox.replies_reminded_on"
REMIND_DAYS, REMIND_LINES = 14, 8
_WORDS = {"invite": "приглашение", "screening_question": "вопросы", "info_request": "просят данные"}
# "acme.co.uk": the company stands before these
_SECOND_LEVEL = {"ac", "co", "com", "edu", "gov", "net", "or", "org"}
_ENDINGS = ("", "ai", "inc", "hq", "labs", "io", "tech", "group")


def _senders(conn: sqlite3.Connection, cfg: AppConfig, since: str) -> list[tuple[str, str]]:
    """(name in the sender's domain, when) of invitations that belong to no application of ours: the process began
    before jobpipe applied there, or outside it."""
    ic = cfg.settings.inbox
    platforms = {d.lower() for d in (*ic.ats_domains, *ic.alert_senders)}
    out = []
    for addr, ts in conn.execute(
            "SELECT m.from_addr, MAX(m.ts) FROM messages m JOIN conversations c ON c.id = m.conversation_id "
            "WHERE m.category = 'invite' AND m.direction = 'in' AND c.application_id IS NULL AND m.ts >= ? "
            "GROUP BY m.from_addr", (since,)).fetchall():
        domain = (addr or "").rpartition("@")[2].lower()
        if any(domain == p or domain.endswith("." + p) for p in platforms) or domain.count(".") < 1:
            continue
        labels = domain.split(".")
        if len(labels) > 2 and len(labels[-1]) == 2 and labels[-2] in _SECOND_LEVEL:
            labels.pop()
        name = labels[-2]
        if len(name) >= 4:
            out.append((name, ts))
    return out


def live_companies(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig) -> dict[str, tuple[str, str]]:
    """{normalised name: (name, when it last moved)} of companies with a process going on now."""
    since = iso(clock.now() - timedelta(days=PROTECT_DAYS))
    out: dict[str, tuple[str, str]] = {}
    for company, ts in conn.execute(
            "SELECT j.company, a.updated_at FROM applications a JOIN jobs j ON j.id = a.job_id "
            "WHERE a.state IN ('screening', 'interview', 'offer') AND a.updated_at >= ? ORDER BY a.updated_at",
            (since,)).fetchall():
        if norm_company(company):
            out[norm_company(company)] = (company, ts)
    senders = _senders(conn, cfg, since)
    if senders:
        ours = conn.execute("SELECT DISTINCT j.company FROM applications a JOIN jobs j ON j.id = a.job_id UNION "
                            "SELECT DISTINCT company FROM jobs WHERE state = 'shortlisted'").fetchall()
        for (company,) in ours:
            key = norm_company(company)
            for name, ts in senders:
                if key and key not in out and key.replace(" ", "") in {name + e for e in _ENDINGS}:
                    out[key] = (company, ts)
    return out


def protect_live(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, notifier: Notifier) -> list[str]:
    """Put companies with a live process into protected.yaml. `/unprotect` wins until the process moves again. Jobs of
    an entry whose `until` has passed are no longer marked."""
    path = cfg.paths.config_dir / "protected.yaml"
    today = clock.now().astimezone(ZoneInfo(cfg.settings.timezone)).date()
    pool = prot.load_file(path)
    active = prot.ProtectedPool(pool, today)
    until = (today + timedelta(days=PROTECT_DAYS)).isoformat()
    added = []
    for key, (company, moved) in live_companies(conn, clock, cfg).items():
        if active.match(company) or conn.execute(
                "SELECT 1 FROM events WHERE entity = 'protected' AND entity_id = ? AND kind = 'removed' AND ts >= ?",
                (key, moved)).fetchone():
            continue
        old = next((e for e in pool.companies if key in map(norm_company, (e.name, *e.aliases))), None)
        if old:                                                  # it was protected before, and that ended
            old.until, old.reason = until, "active_process"
        else:
            pool.companies.append(ProtectedEntry(name=company.strip(), reason="active_process", until=until))
        added.append(company.strip())
    if any(e.until and e.until < today.isoformat() for e in pool.companies):
        prot.unmark_jobs(conn, prot.ProtectedPool(pool, today))
    if not added:
        return []
    prot.save_file(path, pool)
    cfg.protected = pool
    now_active = prot.ProtectedPool(pool, today)
    prot.mark_jobs(conn, now_active)
    for company in added:
        record_event(conn, clock, entity="protected", entity_id=norm_company(company), kind="added", actor="inbox",
                     data={"name": company, "reason": "active_process", "until": until})
    withdrawn = _withdraw_unsent(conn, clock, set(map(norm_company, added)))
    notifier.send("🛡 Идёт процесс, холодных заявок туда больше не шлю: " + ", ".join(added)
                  + f". До {until[8:]}.{until[5:7]}, вернуть раньше: /unprotect <компания>."
                  + (f" Снял неотправленных заявок: {withdrawn}." if withdrawn else ""), silent=True)
    return added


def _withdraw_unsent(conn: sqlite3.Connection, clock: Clock, companies: set[str]) -> int:
    """Applications the threshold chose and nobody has sent yet. One the owner took into work stays and asks."""
    n = 0
    for app_id, state, data, company in conn.execute(
            "SELECT a.id, a.state, a.data_json, j.company FROM applications a JOIN jobs j ON j.id = a.job_id "
            "WHERE a.state IN ('draft', 'ready', 'awaiting_approval')").fetchall():
        if norm_company(company) in companies and ApplicationData.from_json(data).auto_approved:
            transition(conn, clock, "application", app_id, "withdrawn", expected=state, actor="policy",
                       data={"reason": "a process is going on at this company"})
            n += 1
    return n


def _day(ts: str, tz: str) -> str:
    """`, 26.11`. A message keeps the time as its sender wrote it, with or without fractions of a second. Nothing when
    it is not a time: one odd message must not stop the mailbox."""
    try:
        moment = datetime.fromisoformat(ts.replace("Z", "+00:00"))
    except ValueError:
        return ""
    return f", {(moment if moment.tzinfo else moment.replace(tzinfo=UTC)).astimezone(ZoneInfo(tz)):%d.%m}"


def remind_replies(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, notifier: Notifier) -> int:
    """One message a day about conversations whose draft still waits for the owner. A tap on its card («Ответил сам»,
    «Не отвечать») or an answer from the mailbox takes a conversation off the list."""
    now = clock.now().astimezone(ZoneInfo(cfg.settings.timezone))
    today = now.date().isoformat()
    if now.hour < REMIND_HOUR or control.is_paused(conn) or control.get_flag(conn, REMIND_FLAG) == today:
        return 0
    rows = conn.execute(
        "SELECT c.data_json, MAX(m.ts) FROM conversations c JOIN messages m ON m.conversation_id = c.id "
        "AND m.direction = 'in' WHERE c.state = 'draft_ready' GROUP BY c.id").fetchall()
    fresh = iso(clock.now() - timedelta(days=REMIND_DAYS))
    groups: dict[str, dict] = {}
    older = 0
    for data_json, ts in rows:
        if ts < fresh:
            older += 1
            continue
        data = json.loads(data_json or "{}")
        draft = data.get("draft") or {}
        who = data.get("counterpart") or "?"
        g = groups.setdefault(who, {"n": 0, "ts": "", "person": False})
        g["n"] += 1
        g["person"] = g["person"] or not draft.get("web_only")
        if ts >= g["ts"]:
            name = (data.get("name") or "").strip()
            g.update(ts=ts, name=name or who.removeprefix("hh:"), subject=" ".join((data.get("subject") or "").split()),
                     word=_WORDS.get(draft.get("category"), "письмо"))
    if not groups:
        return 0
    order = sorted(groups.values(), key=lambda g: (g["person"], g["ts"]), reverse=True)
    total = sum(g["n"] for g in order)
    lines = [f"⏰ Ждут твоего ответа: {total}. Ответь сегодня, живые процессы остывают."]
    for g in order[:REMIND_LINES]:
        lines.append(f"• {g['name']}, {g['word']}{_day(g['ts'], cfg.settings.timezone)}"
                     + (f" (писем: {g['n']})" if g["n"] > 1 else "")
                     + (f": {g['subject'][:80]}" if g["subject"] else ""))
    rest = total - sum(g["n"] for g in order[:REMIND_LINES])
    if rest:
        lines.append(f"…и ещё {rest}")
    if older:
        lines.append(f"Старше {REMIND_DAYS} дней: {older}")
    lines.append("Черновики и кнопки: /inbox")
    if not notifier.send("\n".join(lines)):
        return 0                                    # not delivered: the next run tries again
    control.set_flag(conn, clock, REMIND_FLAG, today, actor="inbox")
    return total
