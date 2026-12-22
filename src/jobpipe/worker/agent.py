"""`jobpipe worker`: the laptop side (ADR 0006). Long-polls the VM for apply tasks and runs them in a
real browser, one at a time. It decides nothing: answers come from the VM, submit happens only for an
`apply.submit` task, and the pause flag is checked again right before the click.

Started by Windows Task Scheduler at logon (ops/worker/install-worker.ps1): hidden, restarted on
failure, BELOW_NORMAL priority, also on battery. The browser is an ordinary Edge window kept off the screen (the owner's
screen, cursor and focus are untouched; it comes on screen only for a captcha) and runs
one task at a time, so it works alongside the owner; `min_idle_s` > 0 makes it wait for idle instead.
"""
from __future__ import annotations

import contextlib
import json
import logging
import random
import re
import tempfile
import time
from collections.abc import Callable
from dataclasses import dataclass, field
from datetime import UTC, datetime
from pathlib import Path
from urllib.parse import urlsplit

import httpx

from . import system
from .appliers import Applier, ApplierCfg, ApplyError, BlockedError, GoneError, LoginRequired
from .errors import browser_lost, plain_error
from .page import Page, human_pause

log = logging.getLogger("jobpipe.worker")
_STATE = re.compile(r'<template[^>]*id="HH-Lux-InitialState"[^>]*>.*?</template>', re.S)
_CAPTCHA = re.compile(r"captcha|Подтвердите, что вы не робот|не робот", re.I)


RAISE_BUTTON = "[data-qa~=resume-update-button]"   # hh «Поднять в поиске» on a resume
# hh's «Войти» in the page header, and «Страница доступна соискателям» in place of the resume list. ~= matches one word
# of the attribute: hh now writes data-qa="login mainmenu_loginButton" (ADR 0048).
HH_SIGNED_OUT = "[data-qa~=mainmenu_loginButton], [data-qa~=role-forbidden-page]"
HH_LOGIN_NEEDED = "sign in to hh needed"
RAISE_MAX = 10                                     # clicks in one look
RAISE_REACT_S = 10                                 # how long a click gets to show its effect
RAISE_CHECK = "hh asks to confirm you are not a robot (its captcha page): stopped, nothing bypassed"
RAISE_CHALLENGE_FRAME = "iframe[src*=captcha i], iframe[title*=captcha i], iframe[src*=challenge i]"

OWNER_AWAY_S = 300            # no keyboard or mouse this long: nobody can solve a captcha now
TASK_BUDGET_S = 540           # the VM takes a task back 600 s after leasing it: never wait for the owner past that


def profile_of(acfg, platform: str, url: str) -> str:
    """The browser profile a task opens in: the signed-in one only for the sites that need a sign-in."""
    if not acfg.open_profile:
        return platform
    host = (urlsplit(url).hostname or "").lower()
    signed_in = any(host == h or host.endswith("." + h) for h in acfg.login_hosts)
    return platform if signed_in else acfg.open_profile


@dataclass
class WorkerCfg:
    core_url: str                       # http://<vm tailscale ip>:8080
    token: str
    worker_id: str = "laptop"
    profiles_dir: Path = field(default_factory=lambda: Path.home() / ".jobpipe-worker" / "profiles")
    mode: str = "offscreen"              # see worker/page.py: offscreen | visible | headless
    min_idle_s: float = 0               # > 0: wait until the owner is away this long (off-screen: not needed)
    require_ac: bool = False            # True (--ac-only): never on battery
    captcha_wait_s: float = 300         # then on to other sites; the VM retries this one in 30 min
    solver: str = "challenger"          # none | challenger: the free local solver of ADR 0031
    platforms: list[str] = field(default_factory=list)   # only these platforms' tasks (empty: all)


class Core:
    """The VM API, as the worker uses it."""

    def __init__(self, cfg: WorkerCfg, client: httpx.Client | None = None):
        self.cfg = cfg
        self.client = client or httpx.Client(base_url=cfg.core_url.rstrip("/"), timeout=60,
                                             headers={"Authorization": f"Bearer {cfg.token}"})

    def heartbeat(self, info: dict) -> dict:
        r = self.client.post("/worker/heartbeat", json={"worker": self.cfg.worker_id, "info": info})
        r.raise_for_status()        # a 500 is «core unreachable», not a JSONDecodeError about its plain text
        return r.json()

    def lease(self, wait: float = 25) -> dict | None:
        params = {"worker": self.cfg.worker_id, "wait": wait}
        if self.cfg.platforms:
            params["platforms"] = ",".join(self.cfg.platforms)
        r = self.client.get("/worker/lease", params=params, timeout=wait + 15)
        r.raise_for_status()
        return r.json().get("task")

    def _call(self, method: str, url: str, **kw) -> httpx.Response:
        """A read call to the VM, retried for ~2 minutes: a deploy or a dropped tunnel used to fail the
        application with ReadError/ReadTimeout (7 on 2026-12-05). Nothing external happens here."""
        last: Exception | None = None
        for attempt in range(8):
            try:
                r = self.client.request(method, url, **kw)
                if r.status_code >= 500:
                    raise httpx.HTTPStatusError("server error", request=r.request, response=r)
                r.raise_for_status()
                return r
            except (httpx.TransportError, httpx.HTTPStatusError) as e:
                if isinstance(e, httpx.HTTPStatusError) and e.response.status_code < 500:
                    raise
                last = e
                time.sleep(min(5 * (attempt + 1), 20))
        raise last  # type: ignore[misc]

    def resolve(self, app_id: str, fields: list) -> dict:
        return self._call("POST", "/worker/resolve",
                          json={"app_id": app_id, "fields": [f.model_dump() for f in fields]}).json()

    def artifact(self, app_id: str, name: str, dest: Path) -> Path:
        dest.write_bytes(self._call("GET", f"/worker/artifact/{app_id}/{name}").content)
        return dest

    def code(self) -> str | None:
        """The e-mailed code the owner sent in Telegram, if any (handed out once)."""
        try:
            r = self.client.get("/worker/code")
            r.raise_for_status()
            return r.json().get("code")
        except httpx.HTTPError:
            return None

    def result(self, task: dict, kind: str, result: dict, screenshot: Path | None, inline: bool = False) -> dict:
        payload = {"task_id": task["task_id"], "kind": kind, "app_id": task["app_id"], "result": result}
        if inline:          # ADR 0035: the form stays open; an automatic submit comes back in the answer
            payload |= {"inline": True, "worker": getattr(getattr(self, "cfg", None), "worker_id", "inline")}
        files = [("json", (None, json.dumps(payload), "application/json"))]
        if screenshot and screenshot.exists():
            files.append(("screenshot", ("shot.png", screenshot.read_bytes(), "image/png")))
        last: Exception | None = None
        for attempt in range(12):            # ~3 minutes: a busy VM must not turn a sent form into «unknown»
            try:
                r = self.client.post("/worker/result", files=files)
                r.raise_for_status()
                log.info("result %s %s: %s", kind, task.get("app_id"), outcome_text(result))
                return r.json()
            except httpx.HTTPError as e:
                last = e
                if attempt == 0:
                    log.warning("result %s %s not delivered yet: %s", kind, task.get("app_id"), type(e).__name__)
                time.sleep(min(5 * (attempt + 1), 20))
        log.error("result %s %s LOST after 12 tries: %s", kind, task.get("app_id"), outcome_text(result))
        raise last  # type: ignore[misc]


class Worker:
    def __init__(self, cfg: WorkerCfg, appliers: dict[str, ApplierCfg], core: Core,
                 page_factory: Callable[[str], Page], sleep: Callable[[float], None] = time.sleep,
                 rng: random.Random | None = None,
                 solver_factory: Callable[[Page], object] | None = None,
                 on_view: Callable[[bool], None] | None = None):
        self.cfg = cfg
        self.appliers = appliers
        self.core = core
        self.page_factory = page_factory
        self.sleep = sleep
        self.rng = rng or random.Random()
        self.solver_factory = solver_factory
        self.on_view = on_view          # /view, /hide in Telegram: the browser windows on or off the screen
        self.muted = False              # /mute (ADR 0037): no window for a captcha, no waiting for the owner
        self.beat = time.monotonic()    # last sign of life of this loop (the process watchdog reads it)
        self._began = time.monotonic()  # when the task in hand started (the lease runs from then)

    # --- one task ------------------------------------------------------------------------

    def scan(self, task: dict) -> dict:
        """Read a board's search pages in the logged-in browser and hand them to the VM, which parses
        them. A captcha or login page stops the scan (nothing is bypassed); the VM reports it."""
        pages: list[dict] = []
        try:
            page = self.page_factory(task["platform"])
        except Exception as e:  # the profile is in use, the browser is missing...: report, never lose it
            log.exception("browser did not start")
            page = None
            pages.append({"url": "", "error": f"browser did not start: {type(e).__name__}: {str(e)[:150]}"})
        try:
            for url in (task.get("urls", [])[:20] if page else []):
                try:
                    page.goto(url)
                    page.wait(2)
                    html = page.html()
                except Exception as e:  # timeouts: report this page, keep the rest
                    pages.append({"url": url, "error": f"{type(e).__name__}: {str(e)[:200]}"})
                    continue
                if _CAPTCHA.search(html) and not _STATE.search(html):
                    pages.append({"url": url, "error": "captcha or bot check: left for the owner, not bypassed"})
                    break
                m = _STATE.search(html)
                pages.append({"url": url, "html": m.group(0) if m else html[:2_000_000]})
                self.sleep(3)           # one page at a time, at a person's pace
        finally:
            if page is not None:
                page.close()
        payload = {"task_id": task["task_id"], "kind": "scan", "app_id": f"scan:{task['source']}",
                   "result": {"source": task["source"], "pages": pages}}
        r = self.core.client.post("/worker/result",
                                  files=[("json", (None, json.dumps(payload), "application/json"))])
        r.raise_for_status()
        return r.json()

    def read_hh_chats(self, task: dict) -> dict:
        """ADR 0034, phase 1: the hh chats with unread employer messages (10 at most), each message with its
        id, author and text, handed to the VM inbox. Read only: nothing is typed or sent here."""
        messages: list[dict] = []
        chats, err, page = 0, "", None
        try:
            page = self.page_factory("hh")
            page.goto("https://hh.kz/chat")
            page.wait(3)
            if hh_signed_out(page):
                err = HH_LOGIN_NEEDED
            else:
                for chat_id in (page.eval_json(HH_UNREAD_CHATS_JS) or [])[:10]:
                    page.goto(f"https://hh.kz/chat/{chat_id}")
                    page.wait(3)
                    data = page.eval_json(HH_CHAT_JS) or {}
                    if not data.get("vacancy"):
                        continue                 # hh's own chats («Подсказки и советы»): not about a job
                    chats += 1
                    for m in data.get("messages", [])[-10:]:
                        messages.append({"channel": "hh", "chat_id": str(chat_id), "msg_id": str(m["id"]),
                                         "from_name": m.get("author") or "", "company": data.get("company") or "",
                                         "text": m.get("text") or "", "out": bool(m.get("out"))})
                    self.sleep(human_pause(self.rng, 1, 3))
        except Exception as e:  # report, keep what was read
            log.exception("hh chats failed")
            err = f"{type(e).__name__}: {str(e)[:200]}"
        finally:
            if page is not None:
                page.close()
        return self.core.result({**task, "app_id": "hh:chats"}, "chats",
                                {"chats": chats, "messages": messages, "error": err}, None)

    def _raise_outcome(self, page: Page, before: int) -> str:
        """What hh did with a raise click: "raised" (the resume's button turned into «Поднять в HH:MM»: one button
        fewer), "login" or "check" (the tab was moved off the resume pages), "nothing" (the page stayed as it was).
        The «check» is hh's «Подтвердите, что вы не робот»: on 2026-12-13 the clicks at 12:40, 13:00 and 13:31 ended
        there. The old loop found no buttons on that page, took it for the end of the list and counted each click as a
        raise: the owner saw «raised 3, 1, 1» and two resumes raised out of seven."""
        for _ in range(RAISE_REACT_S):
            url = page.url()
            if "/applicant/" not in url:
                return "login" if "/account/login" in url else "check"
            try:
                if page.count(RAISE_BUTTON) < before:
                    return "raised"
            except Exception:                  # the tab is being navigated away: the next look sees where it went
                log.debug("raise: count during a navigation", exc_info=True)
            page.wait(1)
        url = page.url()
        if "/applicant/" not in url:
            return "login" if "/account/login" in url else "check"
        # A challenge drawn over the same page is an embedded frame. Not a search of the page's source for "captcha":
        # hh's ordinary resume list carries that word in its scripts (the real-Edge run found it).
        return "check" if page.exists(RAISE_CHALLENGE_FRAME) else "nothing"

    def raise_resumes(self, task: dict) -> dict:
        """hh «Поднять в поиске» on every resume where hh offers it now (once in 4 hours per resume).
        A sign-in page or hh's captcha stops it at once: nothing is bypassed and nothing is clicked again (CLAUDE.md,
        ADR 0041); the VM tells the owner and holds raising for a while. Only a click that took effect is counted; a
        click that did nothing is reported, not repeated. Nothing else on the account is touched."""
        raised, err, check, page = None, "", False, None
        try:
            page = self.page_factory("hh")
            page.goto("https://hh.kz/applicant/resumes")
            page.wait(2)
            if hh_signed_out(page):
                raised, err = 0, HH_LOGIN_NEEDED        # nothing was clicked: a known outcome, not an unknown one
            elif "/applicant/" not in page.url():       # hh answered the page itself with its check
                raised, check, err = 0, True, RAISE_CHECK
            else:
                # Seen live (2026-12-05): a raised resume's button is replaced by «Поднять в HH:MM», so
                # the first button left is always the next one to raise.
                raised = 0
                for _ in range(RAISE_MAX):
                    before = page.count(RAISE_BUTTON)
                    if before == 0:
                        break
                    page.click(RAISE_BUTTON)
                    outcome = self._raise_outcome(page, before)
                    if outcome == "check":
                        check, err = True, RAISE_CHECK
                        log.warning("hh raise: the check page came after click %d (%s)", raised + 1,
                                    page.url().split("?")[0][:80])
                        break
                    if outcome == "login":
                        err = f"{HH_LOGIN_NEEDED} (hh asked after a click)"
                        break
                    if outcome == "nothing":
                        err = f"hh did not react to a raise click within {RAISE_REACT_S} s: stopped, not repeated"
                        break
                    raised += 1
                    self.sleep(human_pause(self.rng, 2, 5))
        except Exception as e:  # report, never retry an external action blindly
            log.exception("hh raise failed")
            err = f"{type(e).__name__}: {str(e)[:200]}"
        finally:
            if page is not None:
                page.close()
        return self.core.result({**task, "app_id": "hh:resumes"}, "raise",
                                {"key": task.get("key"), "raised": raised, "error": err, "captcha": check}, None)

    def handle(self, task: dict) -> dict:
        if task["type"] == "scan.web":
            return self.scan(task)
        if task["type"] == "hh.raise":
            return self.raise_resumes(task)
        if task["type"] == "hh.chats":
            return self.read_hh_chats(task)
        platform = task["platform"]
        acfg = self.appliers.get(platform)
        self._began = time.monotonic()
        tmp = Path(tempfile.mkdtemp(prefix="jobpipe-"))
        shot = tmp / "shot.png"
        if acfg is None:
            kind = "fill" if task["type"] == "apply.fill" else "submit"
            res = {"ok": False, "error": f"no applier for {platform}"} if kind == "fill" else \
                {"clicked": False, "error": f"no applier for {platform}"}
            return self.core.result(task, kind, res, None)
        try:
            page = self.page_factory(profile_of(acfg, platform, task.get("url") or ""))
        except Exception as e:   # no browser (Playwright missing or broken): nothing was opened or sent
            log.exception("browser did not start")
            err = f"browser did not start: {plain_error(e)}"
            res = ({"ok": False, "error": err, "infra": True} if task["type"] == "apply.fill"
                   else {"clicked": False, "error": err, "infra": True})
            return self.core.result(task, "fill" if task["type"] == "apply.fill" else "submit", res, None)
        self._clicking = False
        try:
            applier = Applier(acfg, page)
            applier.owner_solves = lambda poll: self._owner_solves(applier, task, poll)
            if task["type"] == "apply.fill":
                return self._fill(task, applier, page, tmp, shot)
            return self._submit(task, applier, page, tmp, shot)
        except Exception as e:   # Playwright timeouts etc.: always report, never leave the app hanging
            log.exception("task failed")
            _safe_shot(page, shot)
            if task["type"] == "apply.fill":
                # A browser that went away (laptop standby, a closed window) is not the application's fault: the VM
                # puts it back for a later try and tells the owner once in 6 hours, like a browser that did not start.
                res = {"ok": False, "error": plain_error(e), **({"infra": True} if browser_lost(e) else {})}
                return self.core.result(task, "fill", res, shot)
            # during or after the click the outcome is unknown; before it nothing went out
            return self.core.result(task, "submit", _failed_submit(e, self._clicking, acfg.click_on_submit), shot)
        finally:
            page.close()

    def _prepare(self, task, applier: Applier, page: Page, tmp: Path):
        applier.job_title = task.get("title") or ""
        applier.open(task["url"])
        if applier.captcha() and not self._wait_captcha(applier, task):
            raise ApplyError("captcha or bot check: the solver did not clear it (ADR 0031)")
        fields = applier.scan()
        resolved = self.core.resolve(task["app_id"], fields)
        files: dict[str, str] = {}
        for a in resolved["answers"]:
            v = a["value"]
            if a.get("source") == "cv" and v.startswith("artifact:"):
                app, name = v.removeprefix("artifact:").rsplit(":", 1)  # app ids contain colons
                files[v] = str(self.core.artifact(app, name, tmp / f"cv.{name}"))
            elif a.get("source") == "letter" and next((f for f in fields if f.key == a["key"] and f.kind == "file"),
                                                      None):
                p = tmp / "cover_letter.txt"
                p.write_text(v, encoding="utf-8")
                files[v] = str(p)
        applier.fill(fields, resolved["answers"], files)
        applier.check_filled(fields, resolved["answers"])
        return fields, resolved

    def _fill(self, task, applier, page, tmp, shot) -> dict:
        try:
            _, resolved = self._prepare(task, applier, page, tmp)
            page.screenshot(str(shot))
            result = {"ok": True, "manifest_hash": resolved["hash"]}
        except ApplyError as e:
            _safe_shot(page, shot)
            result = {"ok": False, "error": str(e), "captcha": False, **_kind(e), **_captcha_info(e, applier)}
        if not result["ok"]:
            return self.core.result(task, "fill", result, shot)
        out = self.core.result(task, "fill", result, shot, inline=True)
        sub = out.get("submit") if isinstance(out, dict) else None
        if not sub:
            return out          # the owner decides, or the submit waits in the queue: as before
        # ADR 0035: decide_apply() said submit and the VM handed this worker the submit task: click in
        # the page that is already filled, instead of opening and filling the form again.
        log.info("task %s %s (same page)", sub["type"], sub.get("app_id"))
        self._clicking = False
        try:
            return self._click(sub, applier, page, shot)
        except Exception as e:   # during or after the click the outcome is unknown; before it nothing went out
            log.exception("submit failed")
            _safe_shot(page, shot)
            return self.core.result(sub, "submit", _failed_submit(e, self._clicking, applier.cfg.click_on_submit), shot)

    def _submit(self, task, applier, page, tmp, shot) -> dict:
        try:
            fields, resolved = self._prepare(task, applier, page, tmp)
        except ApplyError as e:
            _safe_shot(page, shot)
            return self.core.result(task, "submit", {"clicked": False, "error": str(e), **_kind(e),
                                                     **_captcha_info(e, applier)}, shot)
        page.screenshot(str(shot))
        missing = [u for u in resolved.get("unanswered", []) if u.get("required")]
        if resolved["hash"] != task.get("manifest_hash") or missing:
            # Never click with a different form or an empty required field: back to the owner.
            return self.core.result(task, "submit", {"clicked": False, "changed": True,
                                                     "new_fields": [f.model_dump() for f in fields]}, shot)
        return self._click(task, applier, page, shot)

    def _click(self, task, applier, page, shot) -> dict:
        """The form is filled and checked: a last look, the pause flag, the click, the outcome."""
        self.sleep(human_pause(self.rng, 0, 2))     # a last look at the form before sending
        if self._paused_now():
            return self.core.result(task, "submit", {"clicked": False, "error": "paused before the click"}, shot)
        self._clicking = True
        self._code_since = datetime.now(UTC).isoformat()   # code mails must be newer than the click
        try:
            # Other exceptions during or after the click go through handle() as clicked=True (unknown).
            confirmed = applier.submit()
        except ApplyError as e:
            _safe_shot(page, shot)
            if (isinstance(e, (GoneError, LoginRequired, BlockedError)) or getattr(applier, "rejected", False)
                    or not getattr(applier, "clicked", False)):
                # refused, a sign-in page, the questions page or a popup that never sent: nothing went out
                return self.core.result(task, "submit", {"clicked": False, "error": str(e), **_kind(e),
                                                         **_captcha_info(e, applier)}, shot)
            if getattr(applier, "rejected", False):
                # the site showed field errors after the click: it refused the form, nothing went out
                return self.core.result(task, "submit", {"clicked": False, "error": str(e)}, shot)
            if getattr(applier, "clicked", False):
                # raised after the click (a post-click check): it may have gone out (S4 review)
                return self.core.result(task, "submit", {"clicked": True, "confirmed": False, "error": str(e)}, shot)
            return self.core.result(task, "submit", {"clicked": False, "error": str(e)}, shot)
        if not confirmed and applier.asks_for_code():
            confirmed = self._wait_code(applier, task)      # the owner types the e-mailed code
        _safe_shot(page, shot)
        res = {"clicked": True, "confirmed": confirmed}
        if applier.captcha_kind:
            res["captcha_kind"] = applier.captcha_kind      # a challenge was met on the way (the owner passed it)
        if not confirmed and applier.asks_for_code():
            res["error"] = "e-mail verification code not entered: the application is NOT sent"
        return self.core.result(task, "submit", res, shot)

    def _paused_now(self) -> bool:
        """The pause flag right before the click. A VM that is busy for a moment gets three tries; if it stays silent
        the error goes up, and the form is reported as not sent: no answer never means «not paused»."""
        for wait in (5, 15):
            try:
                return bool(self.core.heartbeat({"state": "about to submit"}).get("paused"))
            except httpx.HTTPError as e:
                log.warning("pause check before the click: %s, asking again", type(e).__name__)
                self.sleep(wait)
        return bool(self.core.heartbeat({"state": "about to submit"}).get("paused"))

    def _wait_code(self, applier: Applier, task: dict) -> bool:
        """The site wants the e-mailed code. The VM looks it up in the mailbox (only mail newer than
        the submit click, `code_since`) and hands it over; the owner can still type one in Telegram."""
        self.core.heartbeat({"captcha": task["url"],
                             "state": "waiting for the e-mailed code (the VM fetches it)",
                             "code_since": getattr(self, "_code_since", None)})
        waited = 0.0
        while waited < self.cfg.captcha_wait_s:
            self.sleep(10)
            waited += 10
            if applier.confirmed():
                return True
            code = getattr(self.core, "code", lambda: None)()
            if code:
                applier.enter_code(code)          # found in the mailbox or typed by the owner
                for _ in range(6):
                    self.sleep(3)
                    if applier.confirmed():
                        return True
        return False

    def _wait_captcha(self, applier: Applier, task: dict) -> bool:
        """Automatic first (ADR 0031): the local solver gets the whole window; only if it cannot
        clear the challenge does the Edge window come on screen for the owner."""
        solver = self._solver(applier.page)
        if solver is not None:
            self.core.heartbeat({"captcha": task["url"], "captcha_kind": applier.captcha_kind,
                                 "state": "captcha: trying the local solver"})
            # The clock, not the sleeps: one solve() call takes minutes, and counting only the 5 s sleeps
            # held a worker tab on one captcha for hours (2026-12-06). At most 2 attempts as well.
            deadline = time.monotonic() + self.cfg.captcha_wait_s
            waited, attempts = 0.0, 0
            while waited < self.cfg.captcha_wait_s and time.monotonic() < deadline and attempts < 2:
                if not applier.captcha():
                    return True
                attempts += 1
                try:
                    solver.solve()
                except Exception:
                    log.exception("captcha solver failed; leaving it to the owner")
                    break
                self.sleep(5)
                waited += 5
            if not applier.captcha():
                return True
        if system.idle_seconds() > OWNER_AWAY_S:
            # Nobody at the laptop (at night): waiting for the owner only holds the tab. The application
            # fails now and goes back to the queue at 06:00 (requeue_failed); the tab takes the next one.
            return False
        hb = self.core.heartbeat({"captcha": task["url"], "captcha_kind": applier.captcha_kind,
                                  "state": "waiting for the owner to solve a captcha"})
        if self._owner_muted(hb):
            return False                # he asked for quiet (/mute): no window, no wait, like an owner who is away
        show, hide = getattr(applier.page, "show", None), getattr(applier.page, "hide", None)
        if show:
            show()                      # the off-screen window comes onto the screen for the owner
        try:
            return self._captcha_loop(applier)
        finally:
            if hide:
                hide()

    def _owner_solves(self, applier: Applier, task: dict, poll: Callable[[], str]) -> bool:
        """A challenge came up after the click (ADR 0036). The local solver stays out of it: the owner passes it in
        the window, the page then sends the form itself. True: the challenge is gone (`poll()` says anything but
        `captcha`) and the usual outcome check goes on; False: nobody at the laptop, no time left in the task's
        lease, or not passed in `captcha_wait_s`: the page is closed with nothing sent."""
        if system.idle_seconds() > OWNER_AWAY_S:
            return False                # at night waiting would only hold the tab, as before the click
        budget = min(self.cfg.captcha_wait_s, TASK_BUDGET_S - (time.monotonic() - self._began))
        if budget < 30:
            return False
        kind = applier.captcha_kind or "unknown"
        log.info("captcha %s after the click on %s: waiting up to %.0f s for the owner", kind, task["url"], budget)
        hb = self.core.heartbeat({"captcha": task["url"], "captcha_kind": kind,
                                  "state": f"waiting for the owner to solve a captcha ({kind}, after the click)"})
        if self._owner_muted(hb):
            return False                # /mute: the window stays away, the page is closed with nothing sent
        show, hide = getattr(applier.page, "show", None), getattr(applier.page, "hide", None)
        if show:
            show()                      # the off-screen window comes onto the screen for the owner
        try:
            waited, deadline = 0.0, time.monotonic() + budget      # the clock too: a slow poll must not stretch it
            while waited < budget and time.monotonic() < deadline:
                self.sleep(10)
                waited += 10
                try:
                    now = poll()
                except Exception:
                    # the page is navigating: he passed it and the site took the form. Read-only, so the usual
                    # outcome check takes over (and fails the safe way, «clicked, not confirmed», if it cannot).
                    log.debug("captcha poll hit a navigation", exc_info=True)
                    return True
                if now != "captcha":
                    return True
            return False
        finally:
            if hide:
                hide()

    def apply_heartbeat(self, hb: dict) -> None:
        """What the VM said back: /mute is remembered, and /view shows the windows unless the quiet is on."""
        self._owner_muted(hb)
        if self.on_view is not None and "view" in hb:
            self.on_view(bool(hb["view"]) and not self.muted)

    def _owner_muted(self, hb: object) -> bool:
        """Mute mode (ADR 0037): the heartbeat answer says whether the owner asked for quiet. Kept between heartbeats,
        so a captcha met mid-task asks the VM first (the heartbeat that announces it carries the answer)."""
        if isinstance(hb, dict) and "mute" in hb:
            self.muted = bool(hb["mute"])
        return self.muted

    def _solver(self, page: Page) -> object | None:
        """The port's solver, or None (--solver none / a fake page). Injectable for tests."""
        if self.cfg.solver == "none":
            return None
        if self.solver_factory is not None:
            return self.solver_factory(page)
        from ..adapters.captcha import ChallengerSolver

        return ChallengerSolver(page)

    def _captcha_loop(self, applier: Applier) -> bool:
        waited = 0.0
        while waited < self.cfg.captcha_wait_s:
            self.sleep(10)
            waited += 10
            if not applier.captcha():
                return True
        return False

    # --- loop ----------------------------------------------------------------------------

    def ready_to_work(self) -> tuple[bool, str]:
        if self.cfg.require_ac and not system.on_ac_power():
            return False, "on battery"
        idle = system.idle_seconds()
        if idle < self.cfg.min_idle_s:
            return False, f"owner active ({int(idle)} s idle)"
        return True, "ok"

    def run_forever(self) -> None:  # pragma: no cover - the loop is exercised through handle()
        system.lower_priority()
        while True:
            self.beat = time.monotonic()
            try:
                ok, why = self.ready_to_work()
                hb = self.core.heartbeat({"ready": ok, "why": why})
                self.apply_heartbeat(hb)
                if hb.get("paused") or not ok:
                    self.sleep(60)
                    continue
                task = self.core.lease(wait=25)
                if task:
                    self.sleep(human_pause(self.rng, 0, 2))   # a random breath between tasks
                    log.info("task %s %s", task["type"], task.get("app_id") or task.get("source"))
                    began = time.monotonic()
                    with system.keep_awake():            # a task must not be cut by the laptop's standby
                        self.handle(task)
                    log.info("task done %s %s in %.0f s", task["type"], task.get("app_id") or task.get("source"),
                             time.monotonic() - began)
            except httpx.HTTPError as e:
                log.warning("core unreachable: %s", type(e).__name__)
                self.sleep(30)
            except Exception:
                log.exception("worker loop error")
                self.sleep(30)


def hh_signed_out(page: Page) -> bool:
    return "/account/login" in page.url() or page.exists(HH_SIGNED_OUT)


_CLICK_HAPPENED = re.compile(r"performing \w+ action|\w+ action done|scheduled navigations|navigations have finished")


def click_never_happened(e: Exception) -> bool:
    """A Playwright click that timed out while it was still waiting for the element (hidden, covered, disabled):
    its call log never reaches «performing click action», so nothing was pressed and nothing went out. All 76
    click timeouts in the worker log of 2026-12-01..12 were of this kind, and each was reported as «may have
    been sent» (submit_unknown): 4 applications waited for the owner for nothing."""
    msg = str(e)
    return (type(e).__name__ == "TimeoutError" and re.match(r"(?:Locator|Page|Frame)\.click: Timeout", msg) is not None
            and _CLICK_HAPPENED.search(msg) is None)


def click_reason(e: Exception) -> str:
    msg = str(e)
    cover = re.search(r"<([^>\n]{0,60})[^\n]{0,160}intercepts pointer events", msg)
    if cover:
        return f"covered by <{cover.group(1).strip()}>"
    if "element is not visible" in msg:
        return "it stayed hidden"
    if "not enabled" in msg:
        return "it stayed disabled"
    return "it never became clickable"


def _failed_submit(e: Exception, clicking: bool, click_is_the_response: bool = False) -> dict:
    """The result for a submit task that raised, in plain words. A browser lost before the click is the laptop's
    doing and nothing went out: `infra`, so the VM tries again later instead of counting a failed application."""
    if browser_lost(e) and not clicking:
        return {"clicked": False, "error": plain_error(e), "infra": True}
    return _submit_failure(e, plain_error(e), clicking, click_is_the_response)


def _submit_failure(e: Exception, err: str, clicking: bool, click_is_the_response: bool = False) -> dict:
    """The result for a submit that raised: after the click the outcome is unknown, before it nothing went out.
    Where an earlier click may itself be the response (hh: click_on_submit) a later timeout proves nothing."""
    if clicking and not click_is_the_response and click_never_happened(e):
        return {"clicked": False, "error": f"the submit button could not be clicked ({click_reason(e)}): "
                                          "nothing was pressed"}
    if clicking:
        return {"clicked": True, "confirmed": False, "error": err}
    return {"clicked": False, "error": err}


def outcome_text(result: dict) -> str:
    """One short line for the worker log: what a task ended with."""
    if "clicked" in result or "confirmed" in result:
        head = ("confirmed" if result.get("confirmed")
                else "clicked, NOT confirmed" if result.get("clicked") else "not sent")
    else:
        head = "ok" if result.get("ok", True) else "failed"
    flags = [k for k in ("infra", "gone", "login", "changed") if result.get(k)]
    if result.get("captcha") or result.get("captcha_kind"):         # met a challenge, of this kind
        flags.insert(0, "captcha" + (f":{result['captcha_kind']}" if result.get("captcha_kind") else ""))
    err = " ".join(str(result.get("error") or "").split())[:110]
    return " ".join([head, *flags] + ([f"[{err}]"] if err else []))


def _safe_shot(page: Page, shot: Path) -> None:
    with contextlib.suppress(Exception):
        page.screenshot(str(shot))


def _captcha_info(e: Exception, applier: Applier) -> dict:
    """What the VM records when a challenge stopped the task: the flag and which captcha it was."""
    if "captcha" not in str(e):
        return {}
    return {"captcha": True, **({"captcha_kind": applier.captcha_kind} if applier.captcha_kind else {})}


def _kind(e: Exception) -> dict:
    """Flags the VM routes on: a gone posting is skipped quietly, a sign-in wall calls the owner."""
    if isinstance(e, GoneError):
        return {"gone": True}
    if isinstance(e, LoginRequired):
        return {"login": True}
    if isinstance(e, BlockedError):
        return {"blocked": True}
    return {}


# Seen live on almaty.hh.kz (2026-12-05): the chat list items are chatik-open-chat-<id>, a number badge marks
# unread messages; in a chat each message is chatik-chat-message-<id>, the employer's carry an author label
# (chat-bubble-label), the owner's a read mark (chat-bubble-icon-read).
HH_UNREAD_CHATS_JS = r"""
[...document.querySelectorAll('[data-qa^="chatik-open-chat-"]')]
  .filter(e => /\d/.test((e.querySelector('[data-qa=chatik-info-badges]') || {}).innerText || ''))
  .map(e => e.getAttribute('data-qa').replace('chatik-open-chat-', ''))
"""
HH_CHAT_JS = r"""
({company: (document.querySelector('[data-qa=participant-info-title]') || {}).innerText || '',
  vacancy: !!document.querySelector('[data-qa=chatik-header-vacancy-link]'),
  messages: [...document.querySelectorAll('[data-qa^="chatik-chat-message-"]')]
    .filter(m => /^chatik-chat-message-\d+$/.test(m.getAttribute('data-qa')))
    .map(m => ({id: m.getAttribute('data-qa').replace('chatik-chat-message-', ''),
                author: ((m.querySelector('[data-qa=chat-bubble-label]') || {}).innerText || '').trim(),
                text: ((m.querySelector('[data-qa=chat-bubble-text]') || {}).innerText || '').trim(),
                out: !!m.querySelector('[data-qa=chat-bubble-icon-read], ' +
                                       '[data-qa=chatik-chat-message-applicant-action]')}))
    .filter(m => m.text)})
"""
