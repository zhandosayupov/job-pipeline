"""The pinned dashboard: one Telegram message, edited in place after every run and every tap.

It answers "what waits for me and what is going on" without scrolling. The message id lives in the
control table (`dashboard.message_id`); a deleted or too old message is replaced by a new pinned one.
Telegram rejects an edit that changes nothing, so an unchanged text is not sent again.
"""
from __future__ import annotations

import hashlib
import json
import sqlite3

from ..clock import Clock, iso
from ..config.settings import AppConfig
from ..ports.notifier import Buttons
from . import control, mute

KEY_ID, KEY_HASH = "dashboard.message_id", "dashboard.hash"
PLATFORMS = ("greenhouse", "lever", "ashby", "hh")


def build(conn: sqlite3.Connection, cfg: AppConfig, clock: Clock) -> tuple[str, Buttons]:
    from zoneinfo import ZoneInfo

    from .cards import todo_rows

    todo = len(todo_rows(conn, cfg))
    todo_prot = len(todo_rows(conn, cfg, protected=True))
    apps = dict(conn.execute("SELECT state, count(*) FROM applications GROUP BY state").fetchall())
    convs = conn.execute("SELECT count(*) FROM conversations WHERE state = 'draft_ready'").fetchone()[0]
    try:
        open_q = conn.execute("SELECT count(*) FROM questions WHERE state = 'open'").fetchone()[0]
    except sqlite3.OperationalError:        # before migration 0005
        open_q = 0
    waiting_apps = apps.get("awaiting_approval", 0) + apps.get("submit_unknown", 0)
    waiting_apps += conn.execute("SELECT COUNT(*) FROM applications WHERE state = 'apply_failed' "
                                 "AND json_extract(data_json, '$.owner_manual')").fetchone()[0]
    today = iso(clock.now())[:10]
    sent_today = conn.execute("SELECT count(*) FROM events WHERE entity = 'application' AND kind = 'transition' "
                              "AND to_state = 'applied' AND ts >= ?", (today,)).fetchone()[0]
    worker = conn.execute("SELECT last_seen, info_json FROM workers ORDER BY last_seen DESC LIMIT 1").fetchone()
    dry = [p for p in PLATFORMS if control.is_dry_run(conn, p)]
    now = clock.now().astimezone(ZoneInfo(cfg.settings.timezone)).strftime("%d.%m %H:%M")

    lines = [f"📌 jobpipe · {now}"]
    if control.is_paused(conn):
        lines.append("⏸ ПАУЗА: внешние действия остановлены (/resume)")
    if quiet := mute.status_line(conn, clock, cfg.settings.timezone):
        lines.append(quiet)
    lines += [
        "",
        f"🗂 Вакансии ждут решения: {todo}" + (f" · 🛡 protected: {todo_prot} ← /protected" if todo_prot else ""),
        f"❓ Вопросы из форм ждут ответа: {open_q}" + ("  ← /questions" if open_q else ""),
        f"📨 Ждут тебя по заявкам: {waiting_apps}" + ("  ← /pending" if waiting_apps else ""),
        f"✍️ Ответы рекрутерам на проверку: {convs}" + ("  ← /inbox" if convs else ""),
        "",
        "Заявки: в подготовке {p} · готовы {r} · у воркера {f} · отправлено {a} (сегодня {t})".format(
            p=apps.get("draft", 0) + apps.get("tailoring", 0), r=apps.get("ready", 0),
            f=apps.get("filling", 0) + apps.get("submitting", 0), a=apps.get("applied", 0) +
            sum(apps.get(s, 0) for s in ("replied", "screening", "interview", "offer", "rejected", "ghosted")),
            t=sent_today),
    ]
    if any(apps.get(s) for s in ("interview", "offer")):
        lines.append(f"🎯 Интервью {apps.get('interview', 0)} · офферы {apps.get('offer', 0)}")
    if worker:
        info = json.loads(worker["info_json"] or "{}")
        lines.append(f"💻 Воркер: {info.get('why') or info.get('state') or 'на связи'} "
                     f"(сигнал {worker['last_seen'][11:16]} UTC)")
    lines.append("🧪 Dry run (без отправки): " + (", ".join(dry) if dry else "выключен везде"))
    buttons: Buttons = [[(f"🗂 Разобрать ({todo})", "t:next:0")]] if todo else []
    if waiting_apps:
        buttons.append([(f"📨 Заявки ({waiting_apps})", "p:next:0")])
    if open_q:
        buttons.append([(f"❓ Ответить на вопросы ({open_q})", "q:next:0")])
    buttons.append([("🔄 Обновить", "d:refresh:0")])
    return "\n".join(lines), buttons


def _put(conn: sqlite3.Connection, clock: Clock, key: str, value: str) -> None:
    """Bookkeeping, not an owner decision: no event row (set_flag logs every change)."""
    conn.execute("INSERT INTO control(key, value, updated_at) VALUES (?, ?, ?) ON CONFLICT(key) DO UPDATE "
                 "SET value = excluded.value, updated_at = excluded.updated_at", (key, value, iso(clock.now())))


def refresh(conn: sqlite3.Connection, cfg: AppConfig, clock: Clock, notifier) -> bool:
    """Edit the pinned dashboard; a new one is posted and pinned only when the old message is really gone
    (deleted), never on a passing failure (rate limit, network) or an unchanged text. False when the
    notifier cannot."""
    if not all(hasattr(notifier, m) for m in ("post", "edit", "pin")):
        return False
    text, buttons = build(conn, cfg, clock)
    body = text.split("\n", 1)[1] if "\n" in text else text      # the clock line alone is no change
    digest = hashlib.sha256((body + json.dumps(buttons)).encode()).hexdigest()[:16]
    mid = control.get_flag(conn, KEY_ID)
    if mid and control.get_flag(conn, KEY_HASH) == digest:
        return True
    if mid:
        res = notifier.edit(int(mid), text, buttons)
        if res is None:
            return True                       # try again on the next refresh, same message
        if res:
            _put(conn, clock, KEY_HASH, digest)
            return True
        if control.get_flag(conn, KEY_ID) != mid:
            return True                       # another process has just posted the new one
    new = notifier.post(text, buttons=buttons, silent=True)
    if new is None:
        return False
    notifier.pin(new)
    _put(conn, clock, KEY_ID, str(new))
    _put(conn, clock, KEY_HASH, digest)
    return True
