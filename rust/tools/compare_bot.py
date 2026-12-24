"""Run the resident bot in Python and in Rust against a made-up Telegram and compare what the owner sees (ADR 0056).

    uv run python rust/tools/compare_bot.py --rust rust/target/release/jobpipe-rs

Both real processes start on their own copy of one made-up database, take the same commands, taps and messages one by
one, answer the worker's requests, and are stopped with SIGTERM as systemd does it. Compared are the messages (words and
buttons), the worker's answers, every table and the exit code; the resident memory of both is printed. Telegram is a
server on this machine: nothing reaches the network. Linux only.
"""
from __future__ import annotations

import argparse
import http.server
import json
import os
import random
import re
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from email import message_from_bytes
from pathlib import Path

import compare as base
import compare_commands as cmd
from compare import REPO, db_of, edit

WORKER = "made-up-worker-token"
SAID = ["/start", "/help", "/status", "/todo", "/protected", "/pending", "/inbox", "/questions", "/failures", "/funnel",
        "/pause", "/resume", "/mute 30m", "/status@jobpipe_test_bot", "/unmute", "/protect Acme; Beta GmbH",
        "/unprotect Acme", "/rules", "/nonsense", "just words", ("tap", "d:refresh:0"), ("tap", "j:skip:1"),
        ("tap", "x:y:z"), ("stranger", "/status")]

CAN = dict.fromkeys(
    ("can_join_groups", "can_read_all_group_messages", "supports_guest_queries", "supports_inline_queries",
     "can_connect_to_business", "has_main_web_app", "has_topics_enabled", "allows_users_to_create_topics",
     "has_topic_sidebar", "can_manage_bots", "supports_join_request_queries",
     "needs_inline_query_location"), False)


class Telegram:
    """getUpdates hands out one update at a time; everything else is written down."""

    def __init__(self):
        self.updates: list[dict] = []
        self.calls: list[tuple[str, dict]] = []
        self.offset, self.last = 0, time.monotonic()
        self.lock = threading.Condition()

    def say(self, n: int, what) -> None:
        kind, text = what if isinstance(what, tuple) else ("text", what)
        who = {"id": 666 if kind == "stranger" else cmd.OWNER, "is_bot": False, "first_name": "A"}
        message = {"message_id": 1000 + n, "date": 1_800_000_000, "chat": {"id": who["id"], "type": "private"},
                   "from": who, "text": "card" if kind == "tap" else text}
        if kind != "tap" and text.startswith("/"):
            message["entities"] = [{"type": "bot_command", "offset": 0, "length": len(text.split()[0])}]
        body = {"message": message}
        if kind == "tap":
            body = {"callback_query": {"id": str(n), "from": who, "chat_instance": "1", "data": text,
                                       "message": message}}
        with self.lock:
            self.updates.append({"update_id": n, **body})
            self.last = time.monotonic()
            self.lock.notify_all()

    def answer(self, method: str, fields: dict):
        with self.lock:
            if method == "getUpdates":
                self.offset = int(fields.get("offset") or 0)
                self.lock.wait_for(lambda: self.waiting(), timeout=min(int(fields.get("timeout") or 0), 2))
                return self.waiting()
            self.last = time.monotonic()
            if method not in ("getMe", "deleteWebhook"):
                self.calls.append((method, fields))
            if method == "getMe":
                return {"id": 1, "is_bot": True, "first_name": "b", "username": "jobpipe_test_bot", **CAN}
            if method in ("sendMessage", "editMessageText"):
                return {"message_id": 5, "date": 1, "chat": {"id": cmd.OWNER, "type": "private"}, "text": "x"}
            return True

    def waiting(self) -> list[dict]:
        return [u for u in self.updates if u["update_id"] >= self.offset][:1]

    def settled(self, quiet: float, most: float = 15) -> None:
        until = time.monotonic() + most
        while time.monotonic() < until:
            with self.lock:
                if not self.waiting() and time.monotonic() - self.last > quiet:
                    return
            time.sleep(0.02)


class Web(http.server.BaseHTTPRequestHandler):
    telegram: Telegram
    protocol_version = "HTTP/1.1"

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            while size := int(self.rfile.readline().strip() or b"0", 16):
                body += self.rfile.read(size)
                self.rfile.readline()
            self.rfile.readline()
        method = self.path.split("?")[0].rsplit("/", 1)[-1]
        result = self.telegram.answer(method, fields_of(self.headers.get("Content-Type", ""), body))
        data = json.dumps({"ok": True, "result": result}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    do_GET = do_POST

    def log_message(self, *args):
        pass


def fields_of(kind: str, body: bytes) -> dict:
    """The parameters of a call: aiogram sends a form, the others JSON."""
    if "json" in kind:
        return json.loads(body or b"{}")
    if "multipart" in kind:
        parts = message_from_bytes(b"Content-Type: " + kind.encode() + b"\r\n\r\n" + body).get_payload()
        raw = {p.get_param("name", header="content-disposition"): p.get_payload(decode=True).decode() for p in parts}
    else:
        raw = dict(urllib.parse.parse_qsl(body.decode(), keep_blank_values=True))
    return {k: json.loads(v) if k in ("reply_markup", "commands", "entities") else v for k, v in raw.items()}


def words(text: str) -> str:
    """Without what depends on the second, and on the server's own numbers."""
    text = re.sub(r"\b\d\d\.\d\d \d\d:\d\d(:\d\d)?|\b\d\d:\d\d(:\d\d)?\b", "TIME", text)
    text = re.sub(r"\d+([.,]\d+)? (с|мин|ч)\b( назад)?", "AGO", text)
    return cmd.plain(re.sub(r"\d+(\.\d+)? (MB|МБ|GB|ГБ)", "SIZE", text))


def seen(calls: list[tuple[str, dict]]) -> list[str]:
    out = []
    for method, f in calls:
        markup = f.get("reply_markup") or {}
        if isinstance(markup, dict):
            rows = [[[b.get("text"), b.get("callback_data"), b.get("url")] for b in row]
                    for row in markup.get("inline_keyboard") or []]
        else:
            rows = []
        out.append(json.dumps([method, words(str(f.get("text") or "")), rows, f.get("commands")], ensure_ascii=False))
    return out


def ask(port: int, path: str, body: dict | None = None, token: str = WORKER):
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data, {
        "Authorization": f"Bearer {token}", "Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(request, timeout=10) as r:
            return r.status, json.loads(r.read() or b"null")
    except urllib.error.HTTPError as e:
        return e.code, None


def memory(pid: int) -> dict[str, float]:
    text = Path(f"/proc/{pid}/smaps_rollup").read_text()
    return {k: int(re.search(rf"^{k}:\s+(\d+)", text, re.M)[1]) / 1024 for k in ("Rss", "Pss", "Anonymous")}


def python_child(url: str, home: str) -> int:
    """`jobpipe bot` whose Telegram is `url`, for aiogram and for httpx."""
    from aiogram.client.session.base import BaseSession
    from aiogram.client.telegram import TelegramAPIServer

    real, server = BaseSession.__init__, TelegramAPIServer.from_base(f"{url}/https/api.telegram.org")
    BaseSession.__init__ = lambda self, *a, **kw: real(self, *a, **{**kw, "api": server})
    return base.python_child(url, home, False, ["bot"])


def live(which: str, rust: str, home: Path, port: int) -> dict:
    telegram = Telegram()
    server = base.Server(("127.0.0.1", 0), type("Handler", (Web,), {"telegram": telegram}))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{server.server_port}"
    env = {"PATH": os.environ["PATH"], "HOME": str(home), "JOBPIPE_HOME": str(home), "PYTHONUTF8": "1", "TZ": "UTC",
           "JOBPIPE_SECRETS": str(home / "test.env"), "JOBPIPE_PROMPTS": str(REPO / "prompts"),
           "MALLOC_ARENA_MAX": "2", "MALLOC_MMAP_THRESHOLD_": "262144"}       # as in the unit
    args = [rust, "bot", "--replay", url] if which == "rust" else [
        sys.executable, str(Path(__file__).resolve()), "--child", url, str(home)]
    with (home / "err.txt").open("w") as err:
        proc = subprocess.Popen(args, env=env, stdout=err, stderr=err)
    out: dict = {"said": []}
    try:
        for _ in range(300):
            try:
                out["health"] = ask(port, "/healthz")[0]
                break
            except OSError:
                time.sleep(0.05)
        telegram.settled(1.0)
        out["start"] = sorted(seen(telegram.calls))
        for n, what in enumerate(SAID, 1):
            if proc.poll() is not None:
                raise RuntimeError(f"it ended with {proc.returncode}")
            telegram.calls.clear()
            telegram.say(n, what)
            telegram.settled(0.35)
            # the pin follows a few seconds later, with whatever answer comes next
            out["said"].append(sorted(x for x in seen(telegram.calls) if "📌" not in x or "refresh" in str(what)))
        out["worker"] = [ask(port, "/worker/heartbeat", {"worker": "w", "info": {"version": "1"}}),
                         ask(port, "/worker/heartbeat", {"worker": "w"}, "wrong"),
                         ask(port, "/worker/lease?worker=w&wait=0&types=scan.web"), ask(port, "/worker/nothing"),
                         ask(port, "/worker/inbound", {"messages": [{"text": "no id"}, {
                             "chat_id": 1, "msg_id": 2, "text": "Hello", "username": "jane"}]})]
        telegram.settled(3.5)                       # the last refresh of the pin
        out["memory"] = memory(proc.pid)
        t0 = time.monotonic()
        proc.send_signal(signal.SIGTERM)
        out["code"], out["stop_s"] = proc.wait(timeout=30), time.monotonic() - t0
    except Exception as e:
        proc.kill()
        raise RuntimeError(f"{which}: {e!r}\n" + (home / "err.txt").read_text()[-3000:]) from e
    finally:
        server.shutdown()
    return out


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def main() -> int:
    if sys.argv[1:2] == ["--child"]:
        return python_child(sys.argv[2], sys.argv[3])
    ap = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    ap.add_argument("--rust", default=str(REPO / "rust" / "target" / "release" / "jobpipe-rs"))
    args = ap.parse_args()
    rust = str(Path(args.rust).resolve())
    from jobpipe.adapters.storage.db import open_db

    with tempfile.TemporaryDirectory(prefix="jobpipe-commands-") as tmp:
        db = Path(tmp) / "seed.db"
        open_db(db).close()
        cmd.seed(db, random.Random(3))
        base.checkpoint(db)
        (Path(tmp) / "bot").mkdir()
        homes, ports, got, threads = {}, {}, {}, []
        for which in ("python", "rust"):
            home = homes[which] = cmd.make_home(Path(tmp) / "bot" / which, db, cmd.Case(["bot"]))
            port = ports[which] = free_port()
            edit(home / "config" / "settings.yaml",
                 lambda d, port=port: d.update(http={**(d.get("http") or {}), "host": "127.0.0.1", "port": port}))
            with (home / "test.env").open("a") as f:
                f.write(f"WORKER_TOKEN={WORKER}\n")

            def work(which=which):
                got[which] = live(which, rust, homes[which], ports[which])

            threads.append(threading.Thread(target=work))
        base.same_hour(60)
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        if len(got) != 2:
            return 1
        p, r = got["python"], got["rust"]
        bad = sum(cmd.differences(k, p[k], r[k]) for k in ("health", "start", "worker", "code"))
        for what, x, y in zip(SAID, p["said"], r["said"], strict=True):
            bad += cmd.differences(f"after {what!r}", x, y)
        left, right = (cmd.rows(db_of(h)) for h in homes.values())
        for table in left:
            if table not in ("control", "events"):            # they hold when the pin was last redrawn
                bad += cmd.differences(table, left[table], right[table])
        for which in ("python", "rust"):
            m = got[which]["memory"]
            print(f"{which:7} resident {m['Rss']:6.1f} MB, its share {m['Pss']:6.1f} MB, "
                  f"own data {m['Anonymous']:6.1f} MB; stopped in {got[which]['stop_s']:.1f} s")
    answered = sum(map(len, r["said"]))
    print(f"{len(SAID)} commands and taps, {answered} answers: " + ("all equal" if not bad else f"{bad} difference(s)"))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
