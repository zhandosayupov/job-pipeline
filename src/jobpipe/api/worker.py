"""HTTP API for the laptop browser worker (ADR 0006), mounted in the resident bot process.

All routes need `Authorization: Bearer <WORKER_TOKEN>` (secrets.env). Reach it over Tailscale only:
set settings.yaml `http.host` to the VM's Tailscale address (never open the port publicly).

  POST /worker/heartbeat           {"worker": id, "info": {...}} -> {"paused": bool, "view": bool, "mute": bool}
  GET  /worker/lease?worker=&wait= long-poll up to `wait` s (<= 25) -> {"task": {...}} or {"task": null}
  POST /worker/resolve             {"app_id", "fields": [FormField]} -> {"answers": [...], "unanswered": [...]}
  GET  /worker/artifact/{app}/{name}  CV (pdf|tex) or letter file of an application
  POST /worker/result              multipart: "json" {"task_id", "kind": fill|submit|tg_draft|scan, "app_id",
                                   "result"}, optional "screenshot" file
  POST /worker/inbound             {"messages": [...]} from the Telegram userbot (S5): stored and triaged

`lease` takes `types=apply.fill,apply.submit` (the browser worker, default) or `types=tg.draft` (the
userbot). A tg.draft task reserves its side-effect key here, before it is handed out: at most once.
"""
from __future__ import annotations

import asyncio
import hmac
import json
import logging
import re
import time
from contextlib import closing
from datetime import UTC, datetime, timedelta
from pathlib import Path

from aiohttp import web

from ..adapters.storage.db import connect
from ..clock import Clock, SystemClock, iso
from ..config.settings import AppConfig
from ..domain.errors import StaleState
from ..domain.message import InMessage
from ..services import apply as ap
from ..services import control, mute
from ..services.app_data import ApplicationData
from ..services.collect import HH_CHATS, HH_RAISE, WEB_SCAN, end_raise_episode, hold_raise, note_hh_login
from ..services.forms import FormField
from ..services.queue import Queue

log = logging.getLogger("jobpipe.api.worker")

CODE_PENDING, CODE_VALUE = "code.pending", "code.value"   # an e-mailed code the owner sends in Telegram
CODE_OFFERED, CODE_CHECKED = "code.offered", "code.checked_at"   # found in the mailbox, shown to the owner
CODE_SINCE = "code.since"                                 # the submit click: only mail newer than this counts
VIEW_FLAG = "worker.view"                                  # /view, /hide: the worker's windows on screen
CODE_SKEW_S = 30                                          # laptop clock vs. the mail server's
# Subjects the security-code mail arrives with (Greenhouse sends "Security code"); the body regex and
# the timestamp decide, so a wider net here only costs an extra IMAP search.
CODE_SUBJECTS = ["Security code", "verification code", "код подтверждения"]
NO_CODE_PLATFORMS = ("ashby", "lever")                     # never mail a security code (seen so far)
TASK_TYPES = [ap.FILL, ap.SUBMIT, WEB_SCAN, HH_RAISE, HH_CHATS]
WORKER_TYPES = {ap.FILL, ap.SUBMIT, WEB_SCAN, HH_RAISE, HH_CHATS, "tg.draft"}



def _moment(value) -> datetime | None:
    """An ISO timestamp as an aware datetime, whatever its shape ("...Z", "...+00:00", with or without
    fractions): the laptop, the VM and the mail's Date header each write it their own way, and as
    strings those do not order correctly. None when it is not a timestamp."""
    try:
        dt = datetime.fromisoformat(str(value).replace("Z", "+00:00"))
    except ValueError:
        return None
    return dt if dt.tzinfo else dt.replace(tzinfo=UTC)


def _safe_name(value: str) -> str:
    """One path component from a worker-supplied id: no separators, no '.' or '..'."""
    name = re.sub(r"[^\w.-]+", "_", value).lstrip(".")
    return name or "_"

class WorkerAPI:
    def __init__(self, cfg: AppConfig, clock: Clock | None = None, notifier=None, kb_loader=None):
        self.cfg = cfg
        self.clock = clock or SystemClock()
        self.notifier = notifier
        self.kb_loader = kb_loader
        self._captcha_alerted: set[tuple[str, str]] = set()

    def _conn(self):
        return closing(connect(self.cfg.paths.db_path))

    def _token(self) -> str | None:
        return self.cfg.secrets.get("WORKER_TOKEN")

    def authorized(self, request: web.Request) -> bool:
        token = self._token()
        given = request.headers.get("Authorization", "").removeprefix("Bearer ").strip()
        return bool(token) and hmac.compare_digest(given, token)

    # --- sync work -------------------------------------------------------------------------

    def heartbeat(self, worker: str, info: dict) -> dict:
        captcha_url = info.get("captcha")
        for_code = "e-mailed code" in str(info.get("state", ""))
        if for_code and captcha_url and info.get("code_since"):
            self._new_code_prompt(captcha_url, info["code_since"])
        # Once per URL and kind: a captcha met while filling must not silence the code prompt of the
        # same job's submit.
        after_click = "after the click" in str(info.get("state", ""))     # ADR 0036: its own alert, the window is up
        alert_key = (captcha_url, "code" if for_code else "click" if after_click else "captcha")
        if captcha_url and alert_key not in self._captcha_alerted and self.notifier is not None:
            self._captcha_alerted.add(alert_key)
            if for_code:
                # Only a code mailed after the submit click belongs to this application. The click time
                # comes from the laptop's clock, the mail's from the mail server: allow 30 s of skew.
                since = (_moment(info.get("code_since")) or self.clock.now()) - timedelta(seconds=CODE_SKEW_S)
                with self._conn() as conn:
                    control.set_flag(conn, self.clock, CODE_PENDING, captcha_url, actor="worker")
                    control.set_flag(conn, self.clock, CODE_VALUE, "", actor="worker")
                    control.set_flag(conn, self.clock, CODE_SINCE, iso(since), actor="worker")
                self.notifier.send(f"✉️ Нужен код из письма, чтобы отправить заявку: {captcha_url}\n"
                                   "Ищу письмо с кодом в почте и введу его сам. Если код не придёт или не "
                                   "подойдёт — пришли его сюда сообщением. Ждёт до 5 минут.")
            else:
                name = ap.captcha_name(info.get("captcha_kind"))
                label = f" ({name})" if name else ""
                if after_click:
                    # ADR 0036: no solver here, the window is already on the screen
                    self.notifier.send(f"🧩 Капча после «Отправить»{label}: {captcha_url}\n"
                                       "Окно Edge на экране ноута: реши проверку там, заявка отправится сама "
                                       "(жду до 5 минут).")
                else:
                    self.notifier.send(f"🧩 Воркер упёрся в капчу/проверку{label}: {captcha_url}\n"
                                       "Сначала пробует локальный решатель (ADR 0031). Не получилось — окно Edge "
                                       "само появится на экране ноута: реши проверку там, задача продолжится сама "
                                       "(ждёт до 5 минут).")
        with self._conn() as conn:
            conn.execute("INSERT INTO workers(id, last_seen, info_json) VALUES (?, ?, ?) ON CONFLICT(id) DO UPDATE "
                         "SET last_seen = excluded.last_seen, info_json = excluded.info_json",
                         (worker[:64], iso(self.clock.now()), json.dumps(info, ensure_ascii=False)[:4000]))
            # mute: the owner asked for quiet (ADR 0037): no window comes on the screen, no captcha waits for him
            return {"paused": control.is_paused(conn), "view": control.get_flag(conn, VIEW_FLAG) == "1",
                    "mute": mute.is_muted(conn, self.clock)}

    def _new_code_prompt(self, url: str, clicked: str) -> None:
        """A new submit click waits for a code: the flags of the last prompt (the code offered then, the
        last mailbox check) are cleared, or the mailbox is never searched again. Seen live: one code
        offered on 2026-12-04 blocked every later lookup."""
        since = (_moment(clicked) or self.clock.now()) - timedelta(seconds=CODE_SKEW_S)
        with self._conn() as conn:
            if control.get_flag(conn, CODE_PENDING) == url and control.get_flag(conn, CODE_SINCE) == iso(since):
                return                                   # the same prompt, heard again
            control.set_flag(conn, self.clock, CODE_PENDING, url, actor="worker")
            control.set_flag(conn, self.clock, CODE_SINCE, iso(since), actor="worker")
            for flag in (CODE_VALUE, CODE_OFFERED, CODE_CHECKED):
                control.set_flag(conn, self.clock, flag, "", actor="worker")

    def take_code(self) -> str | None:
        """The code for the pending prompt: found in the mailbox, or sent by the owner earlier.
        A code that was already handed out is never offered twice (it did not work, or it did)."""
        with self._conn() as conn:
            value = control.get_flag(conn, CODE_VALUE) or ""
            if not value:
                self._offer_code(conn)
                value = control.get_flag(conn, CODE_VALUE) or ""
            if not value:
                return None
            control.set_flag(conn, self.clock, CODE_VALUE, "", actor="worker")
            control.set_flag(conn, self.clock, CODE_PENDING, "", actor="worker")
            return value

    def _offer_code(self, conn) -> None:
        """While a code prompt is pending: find the security-code mail (every 5 s at most) and hand it
        to the worker, which types it. The owner is told what was entered and can still send another."""
        if not control.get_flag(conn, CODE_PENDING) or control.get_flag(conn, CODE_VALUE):
            return
        if control.get_flag(conn, CODE_OFFERED):
            return                  # that code went out once; a different one must come from the owner
        now = self.clock.now()
        checked = control.get_flag(conn, CODE_CHECKED) or ""
        if checked and checked > iso(now - timedelta(seconds=5)):
            return
        control.set_flag(conn, self.clock, CODE_CHECKED, iso(now), actor="worker")
        since = _moment(control.get_flag(conn, CODE_SINCE)) or now - timedelta(minutes=15)
        found = self.code_from_mail(since=since)
        if not found or self.notifier is None:
            return
        code, subject, _ts = found
        control.set_flag(conn, self.clock, CODE_VALUE, code, actor="worker")
        control.set_flag(conn, self.clock, CODE_OFFERED, code, actor="worker")
        self.notifier.send(f"✉️ {subject}\nКод {code} найден в почте и вводится в форму; результат придёт "
                           "отдельным сообщением. Если код не подошёл — пришли верный сюда сообщением.")

    def code_from_mail(self, since: datetime) -> tuple[str, str, str] | None:
        """The code of the newest security-code mail that arrived at or after `since`."""
        from ..adapters.inbox.mail import security_code
        from ..services.inbox import mailbox_factory

        kb = self.kb_loader() if self.kb_loader else None
        factory = mailbox_factory(self.cfg, kb)
        if factory is None:
            return None
        try:
            with factory() as mb:
                raws = mb.recent_by_subject(CODE_SUBJECTS, since=since.date())
        except Exception:
            return None
        for raw in raws:                    # newest first
            try:
                found = security_code(raw)
            except Exception:                   # a mail nobody can read: the next one may have the code
                log.exception("a mail could not be read for a code")
                continue
            mailed = _moment(found[2]) if found else None
            if found and mailed is not None and mailed >= since:
                return found
        return None

    def lease_once(self, worker: str, types: list[str] | None = None,
                   platforms: list[str] | None = None) -> dict | None:
        types = [t for t in (types or TASK_TYPES) if t in WORKER_TYPES] or TASK_TYPES
        with self._conn() as conn:
            if control.is_paused(conn):
                return None
            q = Queue(conn, self.clock, self.cfg.settings.queue)
            for dead in q.reclaim_expired().dead:
                # A fill that killed the worker three times: its application must not stay in `filling`
                # forever; it goes back to `ready` for a later attempt (a dead submit is submit_lost()).
                app_id = dead.payload.get("app_id")
                row = (conn.execute("SELECT state FROM applications WHERE id = ?", (app_id,)).fetchone()
                       if dead.type == ap.FILL and app_id else None)
                if row is not None and row["state"] == "filling":
                    ap.worker_broken(conn, self.clock, self.notifier, app_id, dead.last_error or "", "filling")
            while True:
                # One submit at a time where a code may be mailed: the code prompt and the mailbox lookup
                # serve one submit. Ashby and Lever mail no code: their submits run alongside.
                t = q.lease(f"worker:{worker[:64]}", types, platforms, single=[ap.SUBMIT],
                            single_except=list(NO_CODE_PLATFORMS))
                if t is None:
                    return None
                if t.type == ap.SUBMIT and conn.execute("SELECT reclaims FROM tasks WHERE id = ?",
                                                         (t.id,)).fetchone()[0]:
                    # Its lease expired with no result: the click may have happened. Never hand it out
                    # again (no blind retry of a submit); the owner decides (S4 review).
                    ap.submit_lost(conn, self.clock, self.notifier, t.payload["app_id"], cfg=self.cfg)
                    q.complete(t.id)
                    continue
                if t.type != "tg.draft":
                    return {"task_id": t.id, "type": t.type, **t.payload}
                out = self._tg_draft_task(conn, q, t)
                if out is not None:
                    return out

    def _tg_draft_task(self, conn, q: Queue, t) -> dict | None:
        """Reserve the key, then hand out chat id and text. An existing key means it already happened
        (or is unknown): the task is completed without acting."""
        conv = conn.execute("SELECT data_json FROM conversations WHERE id = ?", (t.payload["conv_id"],)).fetchone()
        draft = json.loads(conv[0] or "{}").get("draft") if conv else None
        se = control.SideEffects(conn, self.clock)
        if not draft or not se.plan(t.payload["key"], "tg_draft", {"conv_id": t.payload["conv_id"]}):
            if se.status(t.payload["key"]) == "planned":
                # handed out before and never reported (userbot died): unknown, and the owner is told
                se.mark(t.payload["key"], "unknown")
                if self.notifier is not None:
                    self.notifier.send("❓ Userbot пропал, не сообщив, сохранён ли черновик в Telegram. Проверь "
                                       f"чат; повторить: jobpipe effects resolve {t.payload['key']} reset")
            q.complete(t.id)
            return None
        return {"task_id": t.id, "type": t.type, "app_id": t.payload["conv_id"], "key": t.payload["key"],
                "chat_id": draft["reply_to"].get("thread_key"), "text": draft["text"]}

    def inbound(self, messages: list[dict]) -> dict:
        """Telegram messages from the userbot (secondary, job-only account): stored and queued for triage."""
        from ..services import inbox

        kb = self.kb_loader() if self.kb_loader else None
        stored = []
        with self._conn() as conn:
            owner = inbox.owner_addresses(self.cfg, kb)
            for raw in messages[:200]:
                try:
                    m = self._message(raw)
                except (KeyError, TypeError, AttributeError) as e:      # one odd message must not hold up the others
                    log.warning("a message without an id was left out", extra={"data": {"error": repr(e)}})
                    continue
                if inbox.store(conn, self.clock, self.cfg, m, owner=owner, force=True):
                    stored.append(m.id)
            if stored:
                Queue(conn, self.clock, self.cfg.settings.queue).enqueue(
                    "inbox.process", {}, idempotency_key=f"inbox.process:{stored[0]}")
        return {"stored": len(stored)}

    def _message(self, raw: dict) -> InMessage:
        chat, now = str(raw["chat_id"]), iso(self.clock.now())
        common = {"ext_id": f"{chat}:{raw['msg_id']}", "ts": str(raw.get("ts") or now),
                  "text": str(raw.get("text") or "")[:6000], "direction": "out" if raw.get("out") else "in"}
        if raw.get("channel") == "hh":                    # an hh.kz employer chat, read by the laptop worker
            return InMessage(channel="hh", from_addr=f"hh:{str(raw.get('company') or '')[:80]}",
                             from_name=str(raw.get("from_name") or raw.get("company") or "")[:120],
                             thread_key=f"hh:{chat}", **common)
        return InMessage(channel="telegram", from_name=str(raw.get("from_name") or "")[:120], thread_key=chat,
                         from_addr=f"@{raw['username']}" if raw.get("username") else f"tg:{raw.get('from_id')}",
                         **common)

    def resolve(self, app_id: str, fields: list[dict]) -> dict:
        kb = self.kb_loader() if self.kb_loader else None
        if kb is None:
            raise web.HTTPServiceUnavailable(text="knowledge base not available")
        with self._conn() as conn:
            res = ap.resolve_for(conn, self.cfg, kb, app_id, [FormField.model_validate(f) for f in fields])
        return {"answers": [a.model_dump() for a in res.answers],
                "unanswered": [f.model_dump() for f in res.unanswered], "hash": res.manifest_hash()}

    def artifact_path(self, app_id: str, name: str) -> Path | None:
        with self._conn() as conn:
            row = conn.execute("SELECT data_json FROM applications WHERE id = ?", (app_id,)).fetchone()
        if row is None:
            return None
        arts = ApplicationData.from_json(row[0]).artifacts
        path = arts.get(name)
        return Path(path) if path and Path(path).exists() else None

    def result(self, payload: dict, screenshot: Path | None) -> dict:
        kind, app_id, task_id = payload["kind"], payload["app_id"], int(payload["task_id"])
        with self._conn() as conn:
            q = Queue(conn, self.clock, self.cfg.settings.queue)
            if kind == "scan":
                from ..services.collect import Collector

                r = payload["result"]
                res = Collector(conn, self.clock, self.cfg, None, self.notifier).ingest_web_scan(
                    str(r.get("source")), list(r.get("pages") or [])[:50])
                q.complete(task_id)
                return {"outcome": res.status, "new": res.new}
            if kind == "chats":
                r = payload["result"]
                out = self.inbound(list(r.get("messages") or [])[:200]) if r.get("messages") else {"stored": 0}
                from ..services.events import record_event

                record_event(conn, self.clock, entity="hh", entity_id="chats", kind="read", actor="worker",
                             data={"chats": r.get("chats"), "stored": out["stored"],
                                   "error": (r.get("error") or "")[:200]})
                note_hh_login(conn, self.clock, self.notifier, r.get("error") or "")
                q.complete(task_id)
                return {"outcome": "ok", **out}
            if kind == "raise":
                r = payload["result"]
                control.SideEffects(conn, self.clock).mark(str(r.get("key")), "done" if r.get("raised") is not None
                                                           else "unknown")
                from ..services.events import record_event

                if r.get("raised") or r.get("error"):       # a look that found nothing free is no news (ADR 0039)
                    record_event(conn, self.clock, entity="hh", entity_id="resumes", kind="raised", actor="worker",
                                 data={"raised": r.get("raised"), "error": (r.get("error") or "")[:200]})
                note_hh_login(conn, self.clock, self.notifier, r.get("error") or "")
                if r.get("captcha"):                        # hh wants a captcha: stop, tell the owner once (ADR 0041)
                    hold_raise(conn, self.clock, self.notifier, r.get("raised"))
                elif r.get("raised"):
                    end_raise_episode(conn, self.clock)
                q.complete(task_id)
                return {"outcome": "ok"}
            if kind == "tg_draft":
                se = control.SideEffects(conn, self.clock)
                ok = bool(payload["result"].get("ok"))
                se.mark(payload["result"]["key"], "done" if ok else "unknown")
                if self.notifier is not None:
                    self.notifier.send("📝 Черновик ответа лежит в чате Telegram: проверь и отправь сам." if ok else
                                       f"❓ Черновик в Telegram мог не сохраниться: {payload['result'].get('error')}."
                                       f" Проверь чат; jobpipe effects resolve {payload['result']['key']} reset, "
                                       "чтобы повторить.", silent=ok)
                q.complete(task_id)
                return {"outcome": "done" if ok else "unknown"}
            if kind == "fill":
                r = ap.FillResult.model_validate({**payload["result"], "screenshot": str(screenshot) if screenshot
                                                  else None})
                try:
                    route = ap.on_fill_result(conn, self.clock, self.cfg, q, self.notifier, app_id, r)
                except StaleState as e:
                    # A late or duplicate result (the task was re-leased after its lease expired, or a
                    # newer attempt already handled this application). The application is in a coherent
                    # state; the only wrong move is a 500, which makes the worker retry forever.
                    log.info("stale fill result for %s ignored: %s", app_id, e)
                    q.complete(task_id)
                    return {"outcome": "stale"}
                outcome = route.value if route else "failed"
                if route is ap.Route.SUBMIT and payload.get("inline"):
                    # ADR 0035: the worker still holds the filled form; it gets the submit task now and
                    # clicks in the same page instead of opening and filling the form a second time.
                    q.complete(task_id)
                    sub = self._inline_submit(conn, q, app_id, str(payload.get("worker") or "inline"))
                    return {"outcome": outcome, **({"submit": sub} if sub else {})}
            else:
                r = ap.SubmitResult.model_validate({**payload["result"], "screenshot": str(screenshot) if screenshot
                                                    else None})
                kb = self.kb_loader() if self.kb_loader else None
                try:
                    outcome = ap.on_submit_result(conn, self.clock, self.cfg, kb, self.notifier, app_id, r)
                except StaleState as e:
                    # As for a fill: a duplicate (the answer to the first post was lost, so the worker posted
                    # again) or the late result of a superseded attempt. A 500 cannot change it and only keeps the
                    # worker's slot busy for ~3 minutes of retries (about 85 of the bot's 500s, 2026-12). A side
                    # effect marked before the transition stays marked: nothing is sent twice because of it.
                    from ..services.events import record_event

                    log.warning("stale submit result for %s ignored (clicked=%s confirmed=%s): %s",
                                app_id, r.clicked, r.confirmed, e)
                    record_event(conn, self.clock, entity="application", entity_id=app_id, kind="late_result",
                                 actor="worker", data={"kind": "submit", "clicked": r.clicked,
                                                       "confirmed": r.confirmed, "error": (r.error or "")[:200]})
                    q.complete(task_id)
                    return {"outcome": "stale"}
            q.complete(task_id)
        return {"outcome": outcome}

    def _inline_submit(self, conn, q: Queue, app_id: str, worker: str) -> dict | None:
        """The submit task just queued for `app_id`, leased to the worker that filled it, or None when
        another one-at-a-time submit is running (then it waits in the queue as before)."""
        row = conn.execute("SELECT idempotency_key, payload_json FROM tasks WHERE type = ? AND status = 'pending' "
                           "AND json_extract(payload_json, '$.app_id') = ? ORDER BY id DESC LIMIT 1",
                           (ap.SUBMIT, app_id)).fetchone()
        if row is None:
            return None
        platform = json.loads(row["payload_json"]).get("platform") or ""
        if platform not in NO_CODE_PLATFORMS and conn.execute(
                "SELECT 1 FROM tasks WHERE status = 'running' AND type = ? AND COALESCE(json_extract(payload_json, "
                f"'$.platform'), '') NOT IN ({', '.join('?' for _ in NO_CODE_PLATFORMS)}) LIMIT 1",
                (ap.SUBMIT, *NO_CODE_PLATFORMS)).fetchone():
            return None
        t = q.lease_key(row["idempotency_key"], f"worker:{worker[:64]}")
        return {"task_id": t.id, "type": t.type, **t.payload} if t else None

    def screenshot_dir(self, app_id: str) -> Path:
        d = Path(self.cfg.paths.data_dir) / "artifacts" / _safe_name(app_id)
        d.mkdir(parents=True, exist_ok=True)
        return d

    # --- aiohttp ---------------------------------------------------------------------------

    def routes(self) -> list[web.RouteDef]:
        def guard(handler):
            async def wrapped(request: web.Request):
                if not self.authorized(request):
                    raise web.HTTPUnauthorized()
                return await handler(request)
            return wrapped

        async def heartbeat(request):
            body = await request.json()
            return web.json_response(await asyncio.to_thread(self.heartbeat, str(body.get("worker", "?")),
                                                             body.get("info") or {}))

        async def lease(request):
            worker = request.query.get("worker", "?")
            wait = min(float(request.query.get("wait", 25)), 25.0)
            types = [t for t in request.query.get("types", "").split(",") if t] or None
            platforms = [p for p in request.query.get("platforms", "").split(",") if p] or None
            deadline = time.monotonic() + wait
            while True:
                task = await asyncio.to_thread(self.lease_once, worker, types, platforms)
                if task or time.monotonic() >= deadline:
                    return web.json_response({"task": task})
                await asyncio.sleep(1.0)

        async def resolve(request):
            body = await request.json()
            return web.json_response(await asyncio.to_thread(self.resolve, body["app_id"], body["fields"]))

        async def artifact(request):
            path = await asyncio.to_thread(self.artifact_path, request.match_info["app"], request.match_info["name"])
            if path is None:
                raise web.HTTPNotFound()
            return web.FileResponse(path)

        async def result(request):
            reader = await request.multipart()
            payload, shot = None, None
            while (part := await reader.next()) is not None:
                if part.name == "json":
                    payload = json.loads(await part.text())
                elif part.name == "screenshot" and payload is not None:
                    d = self.screenshot_dir(payload["app_id"])
                    shot = d / f"{_safe_name(str(payload.get('kind')))}-{int(time.time())}.png"
                    shot.write_bytes(await part.read())
            if payload is None:
                raise web.HTTPBadRequest(text="json part required first")
            return web.json_response(await asyncio.to_thread(self.result, payload, shot))

        async def code(request):
            return web.json_response({"code": await asyncio.to_thread(self.take_code)})

        async def inbound(request):
            body = await request.json()
            return web.json_response(await asyncio.to_thread(self.inbound, list(body.get("messages") or [])))

        return [
            web.post("/worker/inbound", guard(inbound)),
            web.post("/worker/heartbeat", guard(heartbeat)),
            web.get("/worker/lease", guard(lease)),
            web.get("/worker/code", guard(code)),
            web.post("/worker/resolve", guard(resolve)),
            web.get("/worker/artifact/{app}/{name}", guard(artifact)),
            web.post("/worker/result", guard(result)),
        ]
