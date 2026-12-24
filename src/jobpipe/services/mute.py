"""Mute mode (ADR 0037): the owner asks for quiet (`/mute 2h`), and nothing reaches Telegram until it ends.

While the quiet lasts the notifier holds each message in the database instead of sending it, and the worker keeps its
windows off the screen (it treats the owner as away). When the quiet ends, or at `/unmute`, what was held comes as
ONE digest, never as a burst of cards: the actions the cards carried are still in /pending, /questions and /todo.
"""
from __future__ import annotations

import logging
import re
import sqlite3
from contextlib import closing
from datetime import datetime, timedelta
from pathlib import Path
from zoneinfo import ZoneInfo

from ..adapters.storage.db import connect, tx
from ..clock import Clock, iso, parse_iso
from ..ports.notifier import Buttons, Notifier
from . import control

log = logging.getLogger(__name__)

MUTE_UNTIL = "mute.until"          # ISO time (UTC) the quiet ends; empty or past: not muted
DEFAULT = timedelta(hours=2)
LONGEST = timedelta(hours=24)      # a quiet that never ends would hide everything; the digest must come
KEEP = 200                         # held messages kept; a longer quiet drops the oldest
DIGEST_LINES = 15

_DURATION = re.compile(r"^(\d+(?:[.,]\d+)?)\s*(m|mins?|minutes?|м|мин|минут[ауы]?|h|hrs?|hours?|ч|час|часа|часов|"
                       r"d|days?|д|день|дня|дней)\.?$", re.I)      # «1 месяц» is not a minute
_CLOCK = re.compile(r"^(?:until|till|до)?\s*(\d{1,2})[:.](\d{2})$", re.I)


def until(conn: sqlite3.Connection, clock: Clock) -> datetime | None:
    """When the quiet ends, or None when it is not on (never set, switched off, or over)."""
    value = control.get_flag(conn, MUTE_UNTIL, "") or ""
    if not value:
        return None
    try:
        end = parse_iso(value)
    except ValueError:
        return None
    return end if end > clock.now() else None


def is_muted(conn: sqlite3.Connection, clock: Clock) -> bool:
    return until(conn, clock) is not None


def parse(arg: str, now: datetime, tz: str) -> datetime:
    """The end of the quiet from `/mute <arg>`: «» (2 h), «30m», «2h», «1.5ч», «1d», «до 18:00» / «until 18:00» /
    «18:00» (the next time it is that o'clock on the owner's clock). At most 24 hours."""
    text = (arg or "").strip()
    if not text:
        end = now + DEFAULT
    elif (m := _DURATION.match(text)) is not None:
        amount, unit = float(m.group(1).replace(",", ".")), m.group(2).lower()
        step = timedelta(minutes=1) if unit[0] in "mм" else timedelta(hours=1) if unit[0] in "hч" else timedelta(days=1)
        end = now + step * min(amount, LONGEST / timedelta(minutes=1))
    elif (m := _CLOCK.match(text)) is not None:
        hour, minute = int(m.group(1)), int(m.group(2))
        if hour > 23 or minute > 59:
            raise ValueError(text)
        local = now.astimezone(ZoneInfo(tz))
        target = local.replace(hour=hour, minute=minute, second=0, microsecond=0)
        end = (target if target > local else target + timedelta(days=1)).astimezone(now.tzinfo)
    else:
        raise ValueError(text)
    if end <= now:
        raise ValueError(text)
    return min(end, now + LONGEST)


def span(delta: timedelta) -> str:
    """A length of time for the owner: «45 мин», «2 ч», «1 ч 30 мин»."""
    minutes = max(1, round(delta.total_seconds() / 60))
    hours, rest = divmod(minutes, 60)
    return " ".join(part for part in (f"{hours} ч" if hours else "", f"{rest} мин" if rest else "") if part)


def start(conn: sqlite3.Connection, clock: Clock, end: datetime) -> None:
    control.set_flag(conn, clock, MUTE_UNTIL, iso(end), actor="owner")


def stop(conn: sqlite3.Connection, clock: Clock) -> None:
    control.set_flag(conn, clock, MUTE_UNTIL, "", actor="owner")


def hold(conn: sqlite3.Connection, clock: Clock, text: str, buttons: bool = False) -> None:
    """Keep one message back. The same text again (a retried alert) only raises its count."""
    with tx(conn):
        conn.execute("INSERT INTO held_messages(created_at, text, buttons) VALUES (?, ?, ?) "
                     "ON CONFLICT(text) DO UPDATE SET n = n + 1, buttons = max(buttons, excluded.buttons)",
                     (iso(clock.now()), text, int(buttons)))
        conn.execute("DELETE FROM held_messages WHERE id <= (SELECT max(id) FROM held_messages) - ?", (KEEP,))


def held_count(conn: sqlite3.Connection) -> int:
    return conn.execute("SELECT COALESCE(sum(n), 0) FROM held_messages").fetchone()[0]


def _claim(conn: sqlite3.Connection) -> list[sqlite3.Row]:
    """Take every held message out of the table in one step: two processes never send the same digest."""
    with tx(conn):
        rows = conn.execute("DELETE FROM held_messages RETURNING created_at, text, buttons, n").fetchall()
    return sorted(rows, key=lambda r: r["created_at"])


def digest(rows: list, tz: str) -> str:
    """One message for everything held: the first line of each (oldest first), what had buttons marked, and where
    the owner acts on it."""
    zone = ZoneInfo(tz)
    first = parse_iso(rows[0]["created_at"]).astimezone(zone).strftime("%H:%M")
    last = parse_iso(rows[-1]["created_at"]).astimezone(zone).strftime("%H:%M")
    lines = [f"🔔 Пока была тишина ({first}–{last}): сообщений {sum(r['n'] for r in rows)}"]
    for r in rows[:DIGEST_LINES]:
        head = (r["text"].strip().splitlines() or [""])[0]
        lines.append(("• 🔘 " if r["buttons"] else "• ") + (head if len(head) <= 110 else head[:107] + "…")
                     + (f" (×{r['n']})" if r["n"] > 1 else ""))
    if len(rows) > DIGEST_LINES:
        lines.append(f"… и ещё {len(rows) - DIGEST_LINES}")
    lines.append("Что ждёт тебя: /pending · /questions · /todo · /inbox (🔘 — карточка, кнопки там же)")
    return "\n".join(lines)


def release(conn: sqlite3.Connection, clock: Clock, notifier: Notifier, tz: str) -> int:
    """The quiet is over: the held messages go out as one digest. Returns how many were held. A digest that could not
    be sent is put back, so nothing is lost."""
    if is_muted(conn, clock) or not held_count(conn):        # the usual case costs one read, no write lock
        return 0
    rows = _claim(conn)
    if not rows:
        return 0
    if not notifier.send(digest(rows, tz)):
        with tx(conn):                                   # Telegram did not take it: keep them for the next try
            for r in rows:
                conn.execute("INSERT INTO held_messages(created_at, text, buttons, n) VALUES (?, ?, ?, ?) "
                             "ON CONFLICT(text) DO UPDATE SET n = n + excluded.n",
                             (r["created_at"], r["text"], r["buttons"], r["n"]))
        return 0
    return sum(r["n"] for r in rows)


def status_line(conn: sqlite3.Connection, clock: Clock, tz: str) -> str | None:
    end = until(conn, clock)
    if end is None:
        return None
    held = held_count(conn)
    return (f"🔕 Тишина до {end.astimezone(ZoneInfo(tz)).strftime('%H:%M')}"
            + (f", придержано сообщений: {held}" if held else "") + " (/unmute)")


class QuietNotifier:
    """The owner's notifier with mute mode: while the quiet lasts a message is held, not sent, and `send` answers True
    (for the caller it is handled; callers that retry on False must not pile up). When the quiet has ended, the
    digest of what was held goes out before the next message. Silent edits of the pinned dashboard and everything else
    pass through. If the database cannot be read the message is sent: never lose one to a failed check."""

    def __init__(self, inner: Notifier, db_path: Path, clock: Clock, tz: str):
        self.inner, self.db_path, self.clock, self.tz = inner, db_path, clock, tz

    def send(self, text: str, *, silent: bool = False, buttons: Buttons | None = None) -> bool:
        try:
            with closing(connect(self.db_path)) as conn:
                if is_muted(conn, self.clock):
                    hold(conn, self.clock, text, bool(buttons))
                    return True
                release(conn, self.clock, self.inner, self.tz)
        except Exception:
            log.exception("mute state could not be read: the message is sent")
        return self.inner.send(text, silent=silent, buttons=buttons)

    def send_file(self, path: str, caption: str = "") -> bool:
        try:
            with closing(connect(self.db_path)) as conn:
                if is_muted(conn, self.clock):
                    return True                          # a screenshot or a CV belongs to a held message
                release(conn, self.clock, self.inner, self.tz)
        except Exception:
            log.exception("mute state could not be read: the file is sent")
        return self.inner.send_file(path, caption)

    def __getattr__(self, name: str):
        if name == "inner":                              # not set yet (a copy, a half-built object)
            raise AttributeError(name)
        return getattr(self.inner, name)                 # post, edit, pin: the dashboard is silent
