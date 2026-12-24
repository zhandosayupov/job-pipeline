"""Owner notifications through the Telegram Bot API, for oneshot jobs (ADR 0013).

The bot token is part of the request URL, so errors are reported without the URL.
"""
from __future__ import annotations

import contextlib
import logging
import re
import time
from collections.abc import Callable

import httpx

from ...ports.notifier import Buttons

log = logging.getLogger(__name__)

MAX_LEN = 4000  # Telegram's limit is 4096 characters


_GONE_MSG = re.compile(r"message to edit not found|message can.t be edited|MESSAGE_ID_INVALID", re.I)


class TelegramNotifier:
    def __init__(self, token: str, chat_id: int, client: httpx.Client | None = None,
                 sleep: Callable[[float], None] = time.sleep, retries: int = 2):
        self._url = f"https://api.telegram.org/bot{token}/sendMessage"
        self.chat_id = chat_id
        self.client = client or httpx.Client(timeout=15)
        self.sleep = sleep
        self.retries = retries

    def send(self, text: str, *, silent: bool = False, buttons: Buttons | None = None) -> bool:
        if len(text) > MAX_LEN:
            text = text[: MAX_LEN - 20] + "\n…(обрезано)"
        body = {"chat_id": self.chat_id, "text": text, "disable_web_page_preview": True,
                "disable_notification": silent}
        if buttons:
            body["reply_markup"] = {"inline_keyboard": [[{"text": t, "callback_data": d} for t, d in row]
                                                        for row in buttons]}
        for attempt in range(self.retries + 1):
            try:
                resp = self.client.post(self._url, json=body)
            except httpx.HTTPError as e:
                err = type(e).__name__
                retry_after = 2.0 * (attempt + 1)
            else:
                if resp.status_code == 200:
                    return True
                err = f"HTTP {resp.status_code}"
                retry_after = 2.0 * (attempt + 1)
                if resp.status_code == 429:
                    with contextlib.suppress(ValueError, KeyError, TypeError):
                        retry_after = float(resp.json()["parameters"]["retry_after"])
                elif resp.status_code < 500:
                    with contextlib.suppress(ValueError):
                        err += f": {resp.json().get('description', '')[:200]}"
                    log.error("telegram send failed", extra={"data": {"error": err}})
                    return False
            if attempt < self.retries:
                self.sleep(min(retry_after, 30))
        log.error("telegram send failed", extra={"data": {"error": err}})
        return False

    def _api(self, method: str, body: dict) -> dict | None:
        """One Bot API call; the result object, or None on any failure (the token stays out of logs).
        The refusal text is kept in `last_error` (edit() tells "not modified" from "message gone")."""
        self.last_error = ""
        url = self._url.rsplit("/", 1)[0] + "/" + method
        try:
            resp = self.client.post(url, json=body)
            data = resp.json()
        except (httpx.HTTPError, ValueError) as e:
            log.error("telegram call failed", extra={"data": {"method": method, "error": type(e).__name__}})
            return None
        if not data.get("ok"):
            self.last_error = str(data.get("description") or "")
            if "message is not modified" in self.last_error:
                return {}                     # the same text again: nothing to change, not a failure
            log.warning("telegram call refused", extra={"data": {"method": method,
                                                                 "error": str(data.get("description"))[:200]}})
            return None
        return data.get("result") or {}

    @staticmethod
    def _markup(buttons: Buttons | None) -> dict:
        return {"inline_keyboard": [[{"text": t, "callback_data": d} for t, d in row] for row in buttons or []]}

    def post(self, text: str, *, silent: bool = True, buttons: Buttons | None = None) -> int | None:
        """Send and return the message id (for a message edited later, like the pinned dashboard)."""
        r = self._api("sendMessage", {"chat_id": self.chat_id, "text": text[:MAX_LEN], "disable_notification": silent,
                                      "disable_web_page_preview": True, "reply_markup": self._markup(buttons)})
        return (r or {}).get("message_id")

    def edit(self, message_id: int, text: str, buttons: Buttons | None = None) -> bool | None:
        """True: edited (or already the same). False: the message is gone (deleted, not found), so a new
        one is needed. None: a passing failure (429, network, 5xx): keep the message, try later."""
        r = self._api("editMessageText", {"chat_id": self.chat_id, "message_id": message_id, "text": text[:MAX_LEN],
                                          "disable_web_page_preview": True, "reply_markup": self._markup(buttons)})
        if r is not None:
            return True
        return False if _GONE_MSG.search(getattr(self, "last_error", "")) else None

    def pin(self, message_id: int) -> bool:
        return self._api("pinChatMessage", {"chat_id": self.chat_id, "message_id": message_id,
                                            "disable_notification": True}) is not None

    def send_file(self, path: str, caption: str = "") -> bool:
        """Send a document (CV PDF/TeX, screenshot). One attempt plus one retry on 5xx/timeouts."""
        url = self._url.rsplit("/", 1)[0] + "/sendDocument"
        for attempt in range(2):
            try:
                with open(path, "rb") as fh:
                    resp = self.client.post(url, data={"chat_id": str(self.chat_id), "caption": caption[:1000]},
                                            files={"document": (path.replace("\\", "/").rsplit("/", 1)[-1], fh)},
                                            timeout=60)
            except (httpx.HTTPError, OSError) as e:
                err = type(e).__name__
            else:
                if resp.status_code == 200:
                    return True
                err = f"HTTP {resp.status_code}"
                if resp.status_code < 500:
                    break
            if attempt == 0:
                self.sleep(3)
        log.error("telegram file send failed", extra={"data": {"error": err}})
        return False


class LogNotifier:
    """Fallback when Telegram is not configured: the log says a message was not sent, never what it said."""

    def send(self, text: str, *, silent: bool = False, buttons: Buttons | None = None) -> bool:
        log.warning("notification (telegram not configured)", extra={"data": {"chars": len(text)}})
        return False

    def send_file(self, path: str, caption: str = "") -> bool:
        log.warning("file not sent (telegram not configured)", extra={"data": {"path": path}})
        return False


class RecordingNotifier:
    """Test double."""

    def __init__(self) -> None:
        self.messages: list[str] = []
        self.buttons: list[Buttons | None] = []
        self.files: list[tuple[str, str]] = []
        self.posted: dict[int, tuple[str, Buttons | None]] = {}
        self.pinned: list[int] = []
        self.fail_edit = False

    def post(self, text: str, *, silent: bool = True, buttons: Buttons | None = None) -> int | None:
        mid = 1000 + len(self.posted)
        self.posted[mid] = (text, buttons)
        return mid

    def edit(self, message_id: int, text: str, buttons: Buttons | None = None) -> bool:
        if self.fail_edit or message_id not in self.posted:
            return False
        self.posted[message_id] = (text, buttons)
        return True

    def pin(self, message_id: int) -> bool:
        self.pinned.append(message_id)
        return True

    def send(self, text: str, *, silent: bool = False, buttons: Buttons | None = None) -> bool:
        self.messages.append(text)
        self.buttons.append(buttons)
        return True

    def send_file(self, path: str, caption: str = "") -> bool:
        self.files.append((path, caption))
        return True
