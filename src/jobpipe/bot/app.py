"""The resident process (ADR 0001, 0013): Telegram bot for the owner + /healthz.

Each command opens its own short-lived SQLite connection in a worker thread, so the event loop
never blocks on the database and no connection is shared across threads.
"""
from __future__ import annotations

import asyncio
import json
import logging
import re
from collections.abc import Awaitable, Callable
from contextlib import closing
from typing import Any
from zoneinfo import ZoneInfo

from aiogram import BaseMiddleware, Bot, Dispatcher, F
from aiogram.filters import Command, CommandObject
from aiogram.types import (
    BotCommand,
    CallbackQuery,
    FSInputFile,
    InlineKeyboardButton,
    InlineKeyboardMarkup,
    Message,
    TelegramObject,
)
from aiohttp import web

from .. import __version__
from ..adapters.storage.db import available_migrations, connect, current_version
from ..clock import Clock, SystemClock
from ..config.settings import AppConfig
from ..services import control
from ..services.queue import Queue
from . import status as status_mod

_UI_POOL = None


def _ui(fn, *args):
    """Run a bot handler's work on the bot's own threads. The worker API in the same process shares the
    default pool, and its long calls (form answers, up to 40 s) made taps wait past Telegram's 15 s:
    «Разобрать» did nothing (2026-12-07)."""
    global _UI_POOL
    if _UI_POOL is None:
        from concurrent.futures import ThreadPoolExecutor

        _UI_POOL = ThreadPoolExecutor(max_workers=4, thread_name_prefix="bot-ui")
    return asyncio.get_running_loop().run_in_executor(_UI_POOL, lambda: fn(*args))


log = logging.getLogger(__name__)

COMMANDS = [
    BotCommand(command="todo", description="Разобрать вакансии по одной"),
    BotCommand(command="pending", description="Заявки, которые ждут тебя"),
    BotCommand(command="failures", description="Что не вышло с прошлой сводки"),
    BotCommand(command="protected", description="Protected-вакансии, отдельная очередь"),
    BotCommand(command="questions", description="Вопросы из форм, по одному"),
    BotCommand(command="status", description="Состояние системы"),
    BotCommand(command="shortlist", description="Лучшие вакансии"),
    BotCommand(command="funnel", description="Воронка"),
    BotCommand(command="sources", description="Источники"),
    BotCommand(command="rate", description="Оценить разметку"),
    BotCommand(command="inbox", description="Переписка с рекрутерами"),
    BotCommand(command="wa", description="Сообщение из WhatsApp: /wa номер, дальше текст"),
    BotCommand(command="view", description="Показать окна браузера воркера на ноуте"),
    BotCommand(command="hide", description="Спрятать окна браузера воркера"),
    BotCommand(command="mute", description="Тишина: не отвлекать (/mute 2h)"),
    BotCommand(command="unmute", description="Снять тишину"),
    BotCommand(command="pause", description="Стоп всех внешних действий"),
    BotCommand(command="resume", description="Снять паузу"),
    BotCommand(command="help", description="Список команд"),
]

HELP = (
    "Команды:\n"
    "/todo — вакансии, которые ждут решения, по одной в одном сообщении (↩️ Вернуть — отменить)\n"
    "/pending — заявки, которые ждут тебя: отправить / не отправлять / ушла или нет\n"
    "/failures — что не вышло с прошлой сводки (сама сводка приходит с утренним дайджестом, не по одному)\n"
    "/protected — protected-компании отдельной очередью, от высшей оценки (в /todo их нет)\n"
    "/questions — вопросы из форм без ответа в базе, каждый задаётся один раз (🤖 LLM — ответ из базы)\n"
    "📌 Закреплённое сообщение — сводка, обновляется само\n"
    "/status — очередь, запуски, LLM, источники, пауза\n"
    "/shortlist — лучшие вакансии после разметки\n"
    "/funnel — сколько вакансий и заявок на каждом этапе\n"
    "/sources — последний запуск каждого источника\n"
    "/rate — оценить случайную разметку (👍/👎), считает % согласия\n"
    "/wa <номер или имя> + текст — сообщение рекрутера из WhatsApp, черновик придёт ссылкой wa.me\n"
    "/inbox — переписка с рекрутерами; черновики ответов ждут кнопки «В черновики»\n"
    "/protect <компания> · /unprotect <компания> — protected pool\n"
    "/dryrun <платформа> on|off — DRY_RUN для подачи\n"
    "/reload — перечитать конфиг\n"
    "/view, /hide — показать или спрятать окна браузера воркера на ноуте\n"
    "/mute [срок] — тишина: сообщения придерживаю (придут одним списком), окна воркера не показываю; "
    "/mute 30m · 2h · до 18:00, без срока 2 ч, не больше суток\n"
    "/unmute — снять тишину, придержанное придёт сразу\n"
    "/pause — остановить все внешние действия и текущие задачи (≤10 с)\n"
    "/resume — снять паузу\n"
)


class OwnerOnly(BaseMiddleware):
    """Drop every update that does not come from the owner's Telegram user id."""

    def __init__(self, owner_id: int):
        self.owner_id = owner_id

    async def __call__(
        self,
        handler: Callable[[TelegramObject, dict[str, Any]], Awaitable[Any]],
        event: TelegramObject,
        data: dict[str, Any],
    ) -> Any:
        user = data.get("event_from_user")
        if user is None or user.id != self.owner_id:
            log.warning("update from non-owner ignored", extra={"data": {"user_id": getattr(user, "id", None)}})
            return None
        return await handler(event, data)


class BotService:
    def __init__(self, cfg: AppConfig, clock: Clock | None = None):
        import threading

        self.cfg = cfg
        self.clock = clock or SystemClock()
        self._dash_lock = threading.Lock()
        self._dash_pending = False

    def _conn(self):
        return closing(connect(self.cfg.paths.db_path))

    # --- sync work, run in threads -----------------------------------------------------

    def status_text(self) -> str:
        with self._conn() as conn:
            q = Queue(conn, self.clock, self.cfg.settings.queue)
            snap = status_mod.gather(conn, self.clock, q, self.cfg.settings.timezone, str(self.cfg.paths.db_path))
            return status_mod.render(snap)

    def failures_text(self) -> str:
        """What the next digest will say about failed applications (ADR 0038), on demand."""
        from ..services import failures

        with self._conn() as conn:
            return failures.summary(conn, failures.window_start(conn, self.clock)) or \
                "С прошлой сводки ничего не упало."

    def view(self, on: bool) -> str:
        from ..api.worker import VIEW_FLAG

        with self._conn() as conn:
            control.set_flag(conn, self.clock, VIEW_FLAG, "1" if on else "0", actor="owner")
        return ("👀 Окна браузера воркера появятся на экране ноута в течение минуты (после текущей задачи). "
                "Спрятать: /hide" if on else "🙈 Окна браузера воркера уйдут с экрана в течение минуты.")

    def pause(self) -> str:
        with self._conn() as conn:
            control.set_flag(conn, self.clock, control.PAUSED, "1", actor="owner")
            report = control.stop_running(conn, self.clock, grace_s=self.cfg.settings.runner.kill_grace_s)
        parts = [f"Пауза включена. Остановка заняла {report.elapsed_s} с."]
        if report.terminated:
            parts.append(f"Остановлено процессов: {len(report.terminated)}"
                         + (f" (из них принудительно: {len(report.killed)})" if report.killed else ""))
        else:
            parts.append("Активных задач не было.")
        parts.append("Новые запуски будут сразу завершаться, пока не скажешь /resume.")
        return "\n".join(parts)

    def resume(self) -> str:
        with self._conn() as conn:
            was = control.is_paused(conn)
            control.set_flag(conn, self.clock, control.PAUSED, "0", actor="owner")
        return "Пауза снята." if was else "Паузы и не было."

    def mute(self, arg: str) -> str:
        """Quiet on (ADR 0037): messages are held and come as one digest, the worker shows no window."""
        from ..services import mute as mute_mod

        now = self.clock.now()
        try:
            end = mute_mod.parse(arg, now, self.cfg.settings.timezone)
        except ValueError:
            return ("Не понял срок. Примеры: /mute · /mute 30m · /mute 2h · /mute 1.5ч · /mute до 18:00 "
                    "(без срока — 2 часа, не больше суток).")
        with self._conn() as conn:
            mute_mod.start(conn, self.clock, end)
        self.refresh_dashboard_soon()
        local = end.astimezone(ZoneInfo(self.cfg.settings.timezone)).strftime("%H:%M")
        return (f"🔕 Тишина до {local} ({mute_mod.span(end - now)}). Сообщения придержу и пришлю одним списком, "
                "окна браузера воркера не покажу: если сайт потребует капчу, заявка не отправится и вернётся "
                "в очередь позже. Ответы на твои команды идут как обычно. /unmute — вернуть сразу.")

    def unmute(self) -> str:
        from ..services import mute as mute_mod

        with self._conn() as conn:
            was = mute_mod.until(conn, self.clock) is not None
            held = mute_mod.held_count(conn)
            mute_mod.stop(conn, self.clock)
        self.release_held()
        self.refresh_dashboard_soon()                 # the pin drops its «тишина» line even when nothing was held
        if not was:
            return "Тишины и не было." + (" Придержанное отправлено." if held else "")
        return "🔔 Тишина снята." + (f" Придержано сообщений: {held}, список пришёл отдельным сообщением."
                                     if held else "")

    def release_held(self) -> None:
        """The quiet may have ended by itself: what was held goes out as one digest and the pinned dashboard drops
        its «тишина» line. The bot calls this every minute, and /unmute at once."""
        from ..adapters.notifier.telegram import TelegramNotifier
        from ..services import mute as mute_mod

        token = self.cfg.secrets.get(self.cfg.settings.telegram.token_env)
        owner = self.cfg.settings.telegram.owner_id
        if not token or not owner:
            return
        try:
            with self._conn() as conn:
                if mute_mod.is_muted(conn, self.clock):
                    return
                over = bool(control.get_flag(conn, mute_mod.MUTE_UNTIL, ""))
                sent = mute_mod.release(conn, self.clock, TelegramNotifier(token, owner), self.cfg.settings.timezone)
                if over:
                    mute_mod.stop(conn, self.clock)       # ran out by itself: the flag is cleared, the pin updates
            if over or sent:
                self.refresh_dashboard()
        except Exception:
            log.exception("held messages could not be released")

    # --- S2: protected pool, shortlist, funnel, cards ----------------------------------

    def reload(self) -> str:
        from ..config.settings import load_config

        self.cfg = load_config(self.cfg.paths.home)
        return "Конфиг перечитан. (Задачи по таймерам и так читают его при каждом запуске.)"

    def protect(self, name: str) -> str:
        from ..services import protected as prot

        if not name.strip():
            return "Использование: /protect <компания>, или несколько через «;»"
        lines = []
        with self._conn() as conn:
            for n in filter(None, (x.strip() for x in re.split(r"[;\n]", name))):
                added = prot.protect(self.cfg.paths.config_dir / "protected.yaml", conn, self.clock, n)
                lines.append(f"🛡 {n}: добавлена в protected." if added else f"🛡 {n}: уже в protected.")
        return "\n".join(lines) or "Использование: /protect <компания>"

    def unprotect(self, name: str) -> str:
        from ..services import protected as prot

        if not name.strip():
            return "Использование: /unprotect <компания>"
        with self._conn() as conn:
            removed = prot.unprotect(self.cfg.paths.config_dir / "protected.yaml", conn, self.clock, name)
        return f"{name}: убрана из protected." if removed else f"{name}: в protected её нет."

    def dryrun(self, platform: str, value: str) -> str:
        if not platform or value not in ("on", "off"):
            return "Использование: /dryrun <платформа> on|off   (например /dryrun hh off)"
        with self._conn() as conn:
            control.set_flag(conn, self.clock, f"dry_run.{platform}", "1" if value == "on" else "0", actor="owner")
        return (f"DRY_RUN для {platform}: {'включён — формы только заполняются' if value == 'on' else 'выключен'}.")

    def sources_text(self) -> str:
        with self._conn() as conn:
            rows = conn.execute(
                "SELECT s.source, s.status, s.finished_at, s.fetched, s.new, s.kept, s.error FROM source_runs s "
                "JOIN (SELECT source, MAX(id) id FROM source_runs GROUP BY source) m ON m.id = s.id ORDER BY s.source"
            ).fetchall()
        if not rows:
            return "Источники ещё не запускались."
        lines = ["Источники (последний запуск):"]
        for r in rows:
            err = f" — {json.loads(r['error'])[0][:80]}" if r["error"] else ""
            lines.append(f"{'✅' if r['status'] == 'ok' else '⚠️'} {r['source']}: {r['status']}, "
                         f"получено {r['fetched']}, новых {r['new']}, прошло {r['kept']}{err}")
        return "\n".join(lines)

    def shortlist_text(self, limit: int = 15) -> str:
        with self._conn() as conn:
            rows = conn.execute(
                "SELECT company, title, url, protected, json_extract(data_json, '$.label.score') AS score "
                "FROM jobs WHERE state = 'shortlisted' ORDER BY protected DESC, score DESC LIMIT ?", (limit,)
            ).fetchall()
        if not rows:
            return "Шортлист пуст."
        return "Шортлист:\n" + "\n".join(
            f"{'🛡 ' if r['protected'] else ''}{r['score'] or '?'} · {r['company']} — {r['title']}\n  {r['url']}"
            for r in rows)

    def funnel_text(self) -> str:
        with self._conn() as conn:
            jobs = dict(conn.execute("SELECT state, COUNT(*) FROM jobs GROUP BY state").fetchall())
            apps = dict(conn.execute("SELECT state, COUNT(*) FROM applications GROUP BY state").fetchall())
            from ..services.cards import agreement

            up, total = agreement(conn)
        order = ["discovered", "prefiltered", "labeled", "shortlisted", "skipped", "dropped", "closed"]
        lines = ["Вакансии: " + ", ".join(f"{s} {jobs[s]}" for s in order if jobs.get(s))]
        lines.append("Заявки: " + (", ".join(f"{k} {v}" for k, v in sorted(apps.items())) or "нет"))
        sent = sum(apps.get(s, 0) for s in ("applied", "replied", "screening", "interview", "offer", "rejected",
                                            "ghosted"))
        if sent:
            answered = sum(apps.get(s, 0) for s in ("replied", "screening", "interview", "offer"))
            lines.append(f"Отклики: {sent} · ответили {answered} ({round(100 * answered / sent)}%) · интервью "
                         f"{apps.get('interview', 0) + apps.get('offer', 0)} · отказ {apps.get('rejected', 0)} · "
                         f"тишина {apps.get('ghosted', 0)}")
        if total:
            lines.append(f"Оценка разметки: согласен {up}/{total} ({round(100 * up / total)}%)")
        return "\n".join(lines)

    def job_action(self, action: str, rowid: int) -> str:
        from ..services.cards import handle_job_action

        with self._conn() as conn:
            return handle_job_action(conn, self.clock, self.cfg, action, rowid)

    # --- /todo: one message the owner taps through --------------------------------------

    def todo(self, action: str = "next", rowid: int = 0, protected: bool = False) -> tuple[str, list]:
        """Apply a tap on the /todo or /protected card (go, draft, skip, later, next) and return the next
        card of the same queue."""
        from ..services import cards

        with self._conn() as conn:
            note, undo = "", None
            if action == "top":                      # the /protected command: from the highest score again
                cards.todo_restart(conn, protected)
            elif action == "later":
                cards.todo_later(conn, self.clock, rowid)
                row = conn.execute("SELECT company, title FROM jobs WHERE rowid = ?", (rowid,)).fetchone()
                note, undo = (f"➡️ {row['company']} — {row['title']}: в конец очереди." if row else ""), ("later", rowid)
            elif action in ("go", "draft", "skip"):
                note = cards.handle_job_action(conn, self.clock, self.cfg, action, rowid)
                undo = (action, rowid)
            text, buttons = cards.todo_card(conn, self.cfg, note, undo, protected=protected)
        self.refresh_dashboard_soon()
        return text, buttons

    def pending(self, action: str = "next", rowid: int = 0) -> tuple[str, list]:
        from ..services import apply as ap

        with self._conn() as conn:
            note = ""
            if action != "next":
                note = ap.pending_action(conn, self.clock, Queue(conn, self.clock, self.cfg.settings.queue),
                                         action, rowid)
            text, buttons = ap.pending_card(conn, note)
        self.refresh_dashboard_soon()
        return text, buttons

    def pending_screenshot(self, rowid: int) -> str | None:
        from ..services import apply as ap

        with self._conn() as conn:
            return ap.pending_screenshot(conn, rowid)

    def undo(self, action: str, rowid: int) -> tuple[str, list]:
        from ..services import cards

        with self._conn() as conn:
            note = cards.undo_job_action(conn, self.clock, self.cfg, action, rowid)
            row = conn.execute("SELECT protected FROM jobs WHERE rowid = ?", (rowid,)).fetchone()
            text, buttons = cards.todo_card(conn, self.cfg, note, protected=bool(row and row["protected"]))
        self.refresh_dashboard_soon()
        return text, buttons

    def refresh_dashboard_soon(self, delay_s: float = 3.0) -> None:
        """After a tap: refresh the pinned dashboard in the background, once for a burst of taps, so
        the next card shows at once (the refresh counts every queue and calls Telegram)."""
        import threading

        with self._dash_lock:
            if self._dash_pending:
                return
            self._dash_pending = True

        def run() -> None:
            import time

            time.sleep(delay_s)
            with self._dash_lock:
                self._dash_pending = False
            self.refresh_dashboard()

        threading.Thread(target=run, daemon=True).start()

    def refresh_dashboard(self) -> None:
        from ..adapters.notifier.telegram import TelegramNotifier
        from ..services import dashboard

        token = self.cfg.secrets.get(self.cfg.settings.telegram.token_env)
        if not token or not self.cfg.settings.telegram.owner_id:
            return
        try:
            with self._conn() as conn:
                notifier = TelegramNotifier(token, self.cfg.settings.telegram.owner_id)
                dashboard.refresh(conn, self.cfg, self.clock, notifier)
        except Exception:
            log.exception("dashboard refresh failed")

    # --- form questions (ADR 0030) -------------------------------------------------------

    def question(self, action: str, qid: int = 0, idx: int | None = None) -> tuple[str, list]:
        """A tap on the question queue message; returns the next question for the same message.
        `t` (answer with text) returns the prompt and no buttons: the next text message answers."""
        from ..services import questions

        with self._conn() as conn:
            note = ""
            if action == "a":
                row = conn.execute("SELECT options_json FROM questions WHERE id = ?", (qid,)).fetchone()
                options = json.loads(row["options_json"] or "[]") if row else []
                note = (questions.answer(conn, self.clock, self.cfg, qid, options[idx])
                        if idx is not None and 0 <= idx < len(options) else "Вариант не найден.")
            elif action == "m" and idx is not None:
                questions.toggle(conn, self.clock, qid, idx)
            elif action == "md":
                note = questions.answer_selection(conn, self.clock, self.cfg, qid)
            elif action == "t":
                return questions.ask_text(conn, self.clock, qid), []
            elif action == "n":
                questions.later(conn, self.clock, qid)
            elif action == "l":
                note = questions.queue_llm(conn, self.clock, qid)
                questions.queue_llm_task(conn, self.clock, self.cfg, qid)
            elif action == "x":
                note = questions.skip(conn, self.clock, qid)
            elif action == "u":
                note = questions.undo(conn, self.clock, self.cfg, qid)
            text, buttons = questions.next_card(conn, self.clock, self.cfg, note)
            if action == "a" and note.startswith("✅"):
                buttons = [*buttons, [("↩️ Отменить ответ", f"q:u:{qid}")]]
        self.refresh_dashboard_soon()
        return text, buttons

    def code_pending(self) -> bool:
        """A code prompt counts for 10 minutes after the submit click (the worker waits 5): an old one
        must not swallow the owner's next text (seen: «C++» for a question taken as a code)."""
        from datetime import timedelta

        from ..api.worker import CODE_PENDING, CODE_SINCE
        from ..clock import iso

        with self._conn() as conn:
            since = control.get_flag(conn, CODE_SINCE) or ""
            return bool(control.get_flag(conn, CODE_PENDING)) and since >= iso(
                self.clock.now() - timedelta(minutes=10))

    def take_owner_code(self, text: str) -> str:
        import re as _re

        from ..api.worker import CODE_VALUE

        code = _re.sub(r"[\s-]", "", text or "")
        if not _re.fullmatch(r"[A-Za-z0-9]{4,10}", code):
            return "Это не похоже на код. Пришли только код из письма (4–10 букв/цифр)."
        with self._conn() as conn:
            control.set_flag(conn, self.clock, CODE_VALUE, code, actor="owner")
        return "Ок, передал код воркеру — впишет и отправит. Результат придёт отдельным сообщением."

    def code_decision(self, action: str) -> str:
        from ..api.worker import CODE_OFFERED, CODE_PENDING, CODE_VALUE

        with self._conn() as conn:
            offered = control.get_flag(conn, CODE_OFFERED) or ""
            control.set_flag(conn, self.clock, CODE_OFFERED, "", actor="owner")
            if action == "ok" and offered:
                control.set_flag(conn, self.clock, CODE_VALUE, offered, actor="owner")
                return "✅ Ввожу код и отправляю заявку. Результат придёт отдельным сообщением."
            control.set_flag(conn, self.clock, CODE_PENDING, "", actor="owner")
            return "Ок, код не ввожу: заявка не отправится."

    def question_text_pending(self) -> bool:
        from ..services import questions

        with self._conn() as conn:
            return questions.awaiting_text(conn) is not None

    def question_text(self, text: str) -> tuple[str, list]:
        from ..services import control, questions

        with self._conn() as conn:
            qid = questions.awaiting_text(conn)
            if qid is None:
                return "Нет вопроса, который ждёт ответа.", []
            if text.strip().lower() in ("отмена", "/cancel", "cancel"):
                control.set_flag(conn, self.clock, questions.TEXT_FLAG, "", actor="owner")
                note = "Ок, вопрос остаётся открытым."
            else:
                note = questions.answer(conn, self.clock, self.cfg, qid, text)
            out = questions.next_card(conn, self.clock, self.cfg, note)
            if note.startswith("✅"):
                out = (out[0], [*out[1], [("↩️ Отменить ответ", f"q:u:{qid}")]])
        self.refresh_dashboard_soon()
        return out

    def app_action(self, action: str, rowid: int) -> str:
        from ..services.cards import handle_app_action

        with self._conn() as conn:
            return handle_app_action(conn, self.clock, action, rowid)

    def submit_decision(self, action: str, rowid: int) -> str:
        from ..services.apply import owner_decision

        with self._conn() as conn:
            return owner_decision(conn, self.clock, Queue(conn, self.clock, self.cfg.settings.queue), action, rowid)

    def message_decision(self, action: str, rowid: int) -> str:
        from ..services.inbox import message_decision

        with self._conn() as conn:
            return message_decision(conn, self.clock, Queue(conn, self.clock, self.cfg.settings.queue), action, rowid,
                                    self.cfg)

    def message_buttons(self, rowid: int) -> list:
        from ..services.inbox import card_buttons

        with self._conn() as conn:
            row = conn.execute("SELECT id FROM conversations WHERE rowid = ? AND state = 'draft_ready'",
                               (rowid,)).fetchone()
            return card_buttons(conn, row["id"]) if row else []

    def fill_pending(self) -> bool:
        from ..services.inbox import fill_pending

        with self._conn() as conn:
            return fill_pending(conn, self.clock)

    def fill(self, text: str):
        from ..services.inbox import fill_next

        with self._conn() as conn:
            return fill_next(conn, self.clock, text)

    def whatsapp(self, raw: str) -> str:
        from ..services.inbox import whatsapp_inbound

        with self._conn() as conn:
            return whatsapp_inbound(conn, self.clock, self.cfg, Queue(conn, self.clock, self.cfg.settings.queue), raw)

    def inbox_text(self, limit: int = 40) -> str:
        """/inbox, grouped the way the owner reads it: what needs an answer (interviews first), what looks
        like a newsletter, and what waits for the other side. Russian labels, the sender, the subject and
        how long ago."""
        from ..services.inbox import clean_approvals

        with self._conn() as conn:
            rows = conn.execute(
                "SELECT c.state, c.data_json, c.updated_at, j.company, j.title, m.category, m.from_addr, "
                "m.data_json AS mdata FROM conversations c "
                "LEFT JOIN applications a ON a.id = c.application_id LEFT JOIN jobs j ON j.id = a.job_id "
                "LEFT JOIN messages m ON m.id = (SELECT id FROM messages WHERE conversation_id = c.id "
                "ORDER BY ts DESC LIMIT 1) "
                "WHERE c.state IN ('draft_ready', 'approved', 'waiting', 'triaged', 'new') "
                "ORDER BY c.state IN ('draft_ready', 'triaged', 'new') DESC, c.updated_at DESC LIMIT ?",
                (limit,)).fetchall()
            clean, total = clean_approvals(conn)
        if not rows:
            return "📭 Переписок, которые ждут чего-то, нет."
        now = self.clock.now()

        def ago(ts: str | None) -> str:
            from ..clock import parse_iso

            try:
                h = (now - parse_iso(ts)).total_seconds() / 3600
            except Exception:
                return ""
            return f"{int(h * 60)} мин" if h < 1 else f"{int(h)} ч" if h < 48 else f"{int(h / 24)} дн"

        def who(r, d) -> str:
            if r["company"]:
                return f"{r['company']} — {r['title']}"
            return d.get("name") or d.get("counterpart") or "?"

        def bulk(r) -> bool:
            if re.search(r"linkedin\.com$", r["from_addr"] or ""):
                return False          # a person writing through LinkedIn; its mail carries unsubscribe links
            links = " ".join(str(x) for x in (json.loads(r["mdata"] or "{}").get("links") or []))
            return bool(re.search(r"unsubscribe|newsletter|/ads/|preferences|digest|weekly", links + " "
                                  + (r["from_addr"] or ""), re.I))

        kinds = {"invite": "🎯 Интервью/созвон", "info_request": "📝 Просят данные",
                 "screening_question": "💬 Вопрос"}
        need, news, wait = [], [], []
        for r in rows:
            d = json.loads(r["data_json"] or "{}")
            line = f"{who(r, d)}\n   «{(d.get('subject') or '')[:70]}» · {ago(r['updated_at'])} назад"
            if r["state"] in ("draft_ready", "triaged", "new"):
                if bulk(r):
                    news.append(who(r, d))
                else:
                    rank = {"invite": 0, "info_request": 1}.get(r["category"] or "", 2)
                    need.append((rank, f"{kinds.get(r['category'] or '', '✉️ Письмо')}: {line}"))
            else:
                wait.append(f"• {who(r, d)} · {ago(r['updated_at'])}")
        out = []
        if need:
            out.append(f"✍️ Ждут твоего ответа: {len(need)} (черновики в Gmail)")
            out += [t for _, t in sorted(need, key=lambda x: x[0])]
        if news:
            from collections import Counter

            c = Counter(news)
            out.append("\n📰 Похоже на рассылки, отвечать не нужно: "
                       + ", ".join(f"{k} ×{v}" if v > 1 else k for k, v in c.most_common()))
        if wait:
            out.append(f"\n⏳ Ждём ответа от них: {len(wait)}")
            out += wait[:8]
        if total:
            out.append(f"\nЧерновики, отправленные без правок: {clean}/{total} "
                       f"(автоответы — после {self.cfg.policy.l2_min_clean_approvals})")
        return "\n".join(out)

    def rate_next(self):
        from ..services.cards import next_rating_card

        with self._conn() as conn:
            return next_rating_card(conn)

    def rate(self, vote: str, rowid: int) -> str:
        from ..services.cards import record_rating

        with self._conn() as conn:
            return record_rating(conn, self.clock, rowid, vote)

    def health(self) -> dict[str, Any]:
        with self._conn() as conn:
            version = current_version(conn)
            latest = len(available_migrations())
            return {
                "ok": version == latest,
                "version": __version__,
                "schema": version,
                "schema_latest": latest,
                "paused": control.is_paused(conn),
            }


def build_dispatcher(service: BotService, owner_id: int) -> Dispatcher:
    dp = Dispatcher()
    dp.message.outer_middleware(OwnerOnly(owner_id))
    dp.callback_query.outer_middleware(OwnerOnly(owner_id))

    @dp.message(Command("start", "help"))
    async def _help(message: Message) -> None:
        await message.answer(HELP)

    @dp.message(Command("status"))
    async def _status(message: Message) -> None:
        await message.answer(await _ui(service.status_text))

    @dp.message(Command("failures"))
    async def _failures(message: Message) -> None:
        await message.answer(await _ui(service.failures_text))

    @dp.message(Command("view"))
    async def _view(message: Message) -> None:
        await message.answer(await _ui(service.view, True))

    @dp.message(Command("hide"))
    async def _hide(message: Message) -> None:
        await message.answer(await _ui(service.view, False))

    @dp.message(Command("mute"))
    async def _mute(message: Message, command: CommandObject) -> None:
        await message.answer(await _ui(service.mute, command.args or ""))

    @dp.message(Command("unmute"))
    async def _unmute(message: Message) -> None:
        await message.answer(await _ui(service.unmute))

    @dp.message(Command("pause"))
    async def _pause(message: Message) -> None:
        await message.answer(await _ui(service.pause))

    @dp.message(Command("resume"))
    async def _resume(message: Message) -> None:
        await message.answer(await _ui(service.resume))

    @dp.message(Command("protect"))
    async def _protect(message: Message, command: CommandObject) -> None:
        await message.answer(await _ui(service.protect, command.args or ""))

    @dp.message(Command("unprotect"))
    async def _unprotect(message: Message, command: CommandObject) -> None:
        await message.answer(await _ui(service.unprotect, command.args or ""))

    @dp.message(Command("dryrun"))
    async def _dryrun(message: Message, command: CommandObject) -> None:
        parts = (command.args or "").split()
        await message.answer(await _ui(service.dryrun, parts[0] if parts else "",
                                                     parts[1] if len(parts) > 1 else ""))

    @dp.message(Command("sources"))
    async def _sources(message: Message) -> None:
        await message.answer(await _ui(service.sources_text))

    @dp.message(Command("shortlist"))
    async def _shortlist(message: Message) -> None:
        await message.answer(await _ui(service.shortlist_text), disable_web_page_preview=True)

    @dp.message(Command("funnel"))
    async def _funnel(message: Message) -> None:
        await message.answer(await _ui(service.funnel_text))

    @dp.message(Command("reload"))
    async def _reload(message: Message) -> None:
        await message.answer(await _ui(service.reload))

    @dp.message(Command("rate"))
    async def _rate(message: Message) -> None:
        card = await _ui(service.rate_next)
        if card is None:
            await message.answer("Нечего оценивать: размеченных вакансий нет или все уже оценены.")
            return
        await message.answer(card[0], reply_markup=_keyboard(card[1]), disable_web_page_preview=True)

    async def _append_result(cb: CallbackQuery, result: str) -> None:
        """The card itself shows what happened (no new message to scroll past)."""
        if cb.message is None:
            return
        try:
            body = cb.message.text or cb.message.caption or ""
            await cb.message.edit_text(body + "\n\n" + result, reply_markup=None, disable_web_page_preview=True)
        except Exception:
            await cb.message.edit_reply_markup(reply_markup=None)
            await cb.message.answer(result)
        service.refresh_dashboard_soon()          # in the background: the tap answers at once

    @dp.message(Command("questions"))
    async def _questions(message: Message) -> None:
        text, buttons = await _ui(service.question, "next")
        await message.answer(text, reply_markup=_keyboard(buttons) if buttons else None)

    @dp.message(Command("pending"))
    async def _pending(message: Message) -> None:
        text, buttons = await _ui(service.pending)
        await message.answer(text, reply_markup=_keyboard(buttons) if buttons else None,
                             disable_web_page_preview=True)

    @dp.callback_query(F.data.startswith("p:"))
    async def _pending_button(cb: CallbackQuery) -> None:
        _, action, rowid = cb.data.split(":", 2)
        if action == "shot":                        # the page after the click; the card stays as it is
            path = await _ui(service.pending_screenshot, int(rowid))
            await cb.answer("" if path else "Скриншота нет")
            if path and cb.message is not None:
                await cb.message.reply_photo(FSInputFile(path), caption="Страница после нажатия «отправить»")
            return
        text, buttons = await _ui(service.pending, action, int(rowid))
        await _show_in_place(cb, text, buttons)

    @dp.message(Command("protected"))
    async def _todo_protected(message: Message) -> None:
        text, buttons = await _ui(service.todo, "top", 0, True)
        await message.answer(text, reply_markup=_keyboard(buttons) if buttons else None,
                             disable_web_page_preview=True)

    @dp.message(Command("todo"))
    async def _todo(message: Message) -> None:
        text, buttons = await _ui(service.todo)
        await message.answer(text, reply_markup=_keyboard(buttons) if buttons else None,
                             disable_web_page_preview=True)

    async def _show_in_place(cb: CallbackQuery, text: str, buttons: list) -> None:
        """Edit the tapped message into the next card; from the pinned dashboard, open a new one."""
        await cb.answer()
        if cb.message is None:
            return
        markup = _keyboard(buttons) if buttons else None
        pinned = getattr(getattr(cb.message, "chat", None), "pinned_message", None)
        if (cb.message.text and cb.message.text.startswith("📌")) or \
                (pinned is not None and pinned.message_id == cb.message.message_id):
            await cb.message.answer(text, reply_markup=markup, disable_web_page_preview=True)
            return
        try:
            await cb.message.edit_text(text, reply_markup=markup, disable_web_page_preview=True)
        except Exception:                           # too old to edit or unchanged: send instead
            await cb.message.answer(text, reply_markup=markup, disable_web_page_preview=True)

    @dp.callback_query(F.data.startswith("t:") | F.data.startswith("tp:"))
    async def _todo_button(cb: CallbackQuery) -> None:
        pool, action, rowid = cb.data.split(":", 2)
        text, buttons = await _ui(service.todo, action, int(rowid), pool == "tp")
        await _show_in_place(cb, text, buttons)

    @dp.callback_query(F.data.startswith("u:"))
    async def _undo_button(cb: CallbackQuery) -> None:
        _, action, rowid = cb.data.split(":", 2)
        text, buttons = await _ui(service.undo, action, int(rowid))
        await _show_in_place(cb, text, buttons)

    @dp.callback_query(F.data.startswith("q:"))
    async def _question_button(cb: CallbackQuery) -> None:
        parts = cb.data.split(":")
        action, qid = parts[1], int(parts[2])
        idx = int(parts[3]) if len(parts) > 3 else None
        text, buttons = await _ui(service.question, action, qid, idx)
        if action == "t":
            await cb.answer()
            if cb.message is not None:
                await cb.message.answer(text)
            return
        await _show_in_place(cb, text, buttons)

    @dp.callback_query(F.data.startswith("c:"))
    async def _code_button(cb: CallbackQuery) -> None:
        result = await _ui(service.code_decision, cb.data.split(":")[1])
        await cb.answer(result[:190])
        await _append_result(cb, result)

    @dp.callback_query(F.data.startswith("d:"))
    async def _dashboard_button(cb: CallbackQuery) -> None:
        service.refresh_dashboard_soon()          # in the background: the tap answers at once
        await cb.answer("Обновлено")

    @dp.callback_query(F.data.startswith("j:"))
    async def _job_button(cb: CallbackQuery) -> None:
        """Older job cards: the card itself shows the result and a «Вернуть» button."""
        _, action, rowid = cb.data.split(":", 2)
        result = await _ui(service.job_action, action, int(rowid))
        await cb.answer(result[:190])
        if cb.message is not None:
            undo = [[("↩️ Вернуть", f"u:{action}:{rowid}")]] if action in ("go", "draft", "skip") else []
            try:
                await cb.message.edit_text((cb.message.text or "") + "\n\n" + result,
                                           reply_markup=_keyboard(undo) if undo else None,
                                           disable_web_page_preview=True)
            except Exception:
                await cb.message.answer(result, disable_web_page_preview=True)
        service.refresh_dashboard_soon()          # in the background: the tap answers at once

    @dp.callback_query(F.data.startswith("a:"))
    async def _app_button(cb: CallbackQuery) -> None:
        _, action, rowid = cb.data.split(":", 2)
        result = await _ui(service.app_action, action, int(rowid))
        await cb.answer(result[:190])
        await _append_result(cb, result)

    @dp.callback_query(F.data.startswith("s:"))
    async def _submit_button(cb: CallbackQuery) -> None:
        _, action, rowid = cb.data.split(":", 2)
        result = await _ui(service.submit_decision, action, int(rowid))
        await cb.answer(result[:190])
        await _append_result(cb, result)

    @dp.callback_query(F.data.startswith("m:"))
    async def _message_button(cb: CallbackQuery) -> None:
        _, action, rowid = cb.data.split(":", 2)
        result = await _ui(service.message_decision, action, int(rowid))
        await cb.answer(result[:190])
        if action == "save":                       # the draft still waits: its other buttons stay
            if cb.message is not None:
                buttons = await _ui(service.message_buttons, int(rowid))
                await cb.message.edit_reply_markup(reply_markup=_keyboard(buttons) if buttons else None)
                await cb.message.answer(result)
            return
        await _append_result(cb, result)

    @dp.message(Command("wa"))
    async def _wa(message: Message, command: CommandObject) -> None:
        raw = (message.text or "").split(maxsplit=1)[1] if len((message.text or "").split(maxsplit=1)) > 1 else ""
        await message.answer(await _ui(service.whatsapp, raw), disable_web_page_preview=True)

    @dp.message(Command("inbox"))
    async def _inbox(message: Message) -> None:
        await message.answer(await _ui(service.inbox_text), disable_web_page_preview=True)

    @dp.callback_query(F.data.startswith("r:"))
    async def _rate_button(cb: CallbackQuery) -> None:
        _, vote, rowid = cb.data.split(":", 2)
        result = await _ui(service.rate, vote, int(rowid))
        await cb.answer(result[:190])
        if cb.message is not None:
            await cb.message.edit_reply_markup(reply_markup=None)
            nxt = await _ui(service.rate_next)
            if nxt is None:
                await cb.message.answer(result + "\nВсё оценено.")
            else:
                await cb.message.answer(nxt[0], reply_markup=_keyboard(nxt[1]), disable_web_page_preview=True)

    @dp.message(F.text)
    async def _plain(message: Message) -> None:
        """Plain text: the answer to a form question, the value for a pending «✍️ Заполнить», else a hint."""
        # «✍️ Текстом» on a question is an explicit request: it wins over a code prompt.
        if await _ui(service.question_text_pending):
            text, buttons = await _ui(service.question_text, message.text or "")
            await message.answer(text, reply_markup=_keyboard(buttons) if buttons else None)
        elif await _ui(service.code_pending):
            await message.answer(await _ui(service.take_owner_code, message.text or ""))
        elif await _ui(service.fill_pending):
            text, buttons = await _ui(service.fill, message.text or "")
            await message.answer(text, reply_markup=_keyboard(buttons) if buttons else None,
                                 disable_web_page_preview=True)
        else:
            await message.answer("Не понял. /help — список команд.")

    return dp


def _keyboard(buttons) -> InlineKeyboardMarkup:
    return InlineKeyboardMarkup(inline_keyboard=[[InlineKeyboardButton(text=t, callback_data=d) for t, d in row]
                                                 for row in buttons])


def build_web_app(service: BotService, worker_api=None) -> web.Application:
    async def healthz(request: web.Request) -> web.Response:
        try:
            body = await _ui(service.health)
        except Exception as e:  # the endpoint must answer even when the DB is broken
            body = {"ok": False, "error": type(e).__name__}
        return web.json_response(body, status=200 if body.get("ok") else 503, dumps=json.dumps)

    app = web.Application(client_max_size=20 * 1024 * 1024)  # screenshots
    app.router.add_get("/healthz", healthz)
    if worker_api is not None and worker_api._token():
        app.add_routes(worker_api.routes())
    return app


def _kb_loader(cfg: AppConfig):
    def load():
        from ..services import kb as kbmod

        try:
            return kbmod.load(cfg.paths.home / "kb")
        except Exception:
            log.exception("knowledge base could not be loaded")
            return None
    return load


async def run_bot(cfg: AppConfig) -> None:
    token = cfg.secrets.get(cfg.settings.telegram.token_env)
    owner_id = cfg.settings.telegram.owner_id
    if not token or not owner_id:
        raise SystemExit(
            f"Telegram is not configured: set {cfg.settings.telegram.token_env} in secrets.env "
            "and telegram.owner_id in settings.yaml"
        )
    service = BotService(cfg)
    bot = Bot(token)
    dp = build_dispatcher(service, owner_id)

    from ..adapters.notifier.telegram import TelegramNotifier
    from ..api.worker import WorkerAPI
    from ..services.mute import QuietNotifier

    # The worker's alerts and results go through the quiet filter (mute mode, ADR 0037); the dashboard does not.
    quiet = QuietNotifier(TelegramNotifier(token, owner_id), cfg.paths.db_path, service.clock, cfg.settings.timezone)
    worker_api = WorkerAPI(cfg, notifier=quiet, kb_loader=_kb_loader(cfg))
    runner = web.AppRunner(build_web_app(service, worker_api))
    await runner.setup()
    site = web.TCPSite(runner, cfg.settings.http.host, cfg.settings.http.port)
    await site.start()
    log.info("healthz listening", extra={"data": {"host": cfg.settings.http.host, "port": cfg.settings.http.port}})

    try:
        await bot.set_my_commands(COMMANDS)
        await _ui(service.refresh_dashboard)     # no "started" message: the pin shows it
    except Exception:
        log.exception("startup message failed")
    async def release_when_quiet_ends() -> None:
        while True:                                   # a quiet that ends by itself sends its digest within a minute
            await asyncio.sleep(60)
            try:
                await _ui(service.release_held)
            except Exception:
                log.exception("release of held messages failed")

    releaser = asyncio.create_task(release_when_quiet_ends())
    try:
        await dp.start_polling(bot, handle_signals=True)
    finally:
        releaser.cancel()
        await runner.cleanup()
        await bot.session.close()
