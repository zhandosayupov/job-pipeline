"""One browser per profile, tasks in tabs: needs Playwright and a browser (the laptop worker;
in CI the job `browser`), skipped elsewhere."""
import os
import pathlib
import threading
import time

import pytest

pytest.importorskip("playwright.sync_api")


@pytest.mark.skipif(not os.environ.get("JOBPIPE_BROWSER_CHANNEL") and os.name != "nt",
                    reason="needs a local browser")
def test_two_tasks_share_one_browser_in_two_tabs(tmp_path: pathlib.Path):
    from jobpipe.worker.page import BrowserHosts, CdpPage

    os.environ.setdefault("JOBPIPE_BROWSER_CHANNEL", "msedge")
    hosts = BrowserHosts(tmp_path, mode="headless", idle_close_s=1)
    seen = {}

    def task(i):
        p = CdpPage(hosts, "greenhouse")
        start = time.time()
        p._page.set_content("<input id=a>")
        p.fill("#a", f"hello {i}")
        time.sleep(2)
        seen[i] = (p._page.input_value("#a"), start, time.time())
        p.close()

    threads = [threading.Thread(target=task, args=(i,)) for i in (1, 2)]
    [t.start() for t in threads]
    [t.join(60) for t in threads]
    hosts.close_all()
    assert seen[1][0] == "hello 1" and seen[2][0] == "hello 2"   # each tab kept its own field
    (_, s1, e1), (_, s2, e2) = seen[1], seen[2]
    assert s1 < e2 and s2 < e1                                 # the two tasks ran at the same time


def test_a_port_file_left_by_a_killed_browser_is_not_used(tmp_path: pathlib.Path, monkeypatch):
    """Playwright returns from the launch before Edge has necessarily written its DevTools port, so the file of a
    killed browser must be gone before the launch. A fake browser that writes it late makes the race certain."""
    from playwright import sync_api

    from jobpipe.worker.page import BrowserHosts

    marker = tmp_path / "hh" / "DevToolsActivePort"
    marker.parent.mkdir()
    marker.write_text("1\n", encoding="utf-8")

    class Keeper:
        def wait_for_timeout(self, ms):
            time.sleep(0.05)

    class Context:
        def __init__(self):
            self.pages = [Keeper()]

        def close(self):
            pass

    class Playwright:
        def __init__(self):
            self.chromium = self

        def start(self):
            return self

        def stop(self):
            pass

        def launch_persistent_context(self, *a, **kw):
            threading.Timer(0.5, marker.write_text, ("2\n",), {"encoding": "utf-8"}).start()
            return Context()

    monkeypatch.setattr(sync_api, "sync_playwright", Playwright)
    hosts = BrowserHosts(tmp_path, mode="headless")
    try:
        assert hosts.acquire("hh")[0] == "http://127.0.0.1:2"
    finally:
        hosts.close_all()


@pytest.mark.skipif(not os.environ.get("JOBPIPE_BROWSER_CHANNEL") and os.name != "nt",
                    reason="needs a local browser")
def test_a_new_tab_still_loads_after_the_browser_idled(tmp_path: pathlib.Path):
    """2026-12-05: every task after the browser had idled timed out in goto: the host's Playwright did not
    serve the browser's messages while idle, and new tabs waited for it."""
    from jobpipe.worker.page import BrowserHosts, CdpPage

    os.environ.setdefault("JOBPIPE_BROWSER_CHANNEL", "msedge")
    hosts = BrowserHosts(tmp_path, mode="headless")
    try:
        for _ in range(3):
            p = CdpPage(hosts, "ashby", timeout_ms=10000)
            p._page.goto("data:text/html,<p>ok</p>")
            assert p._page.inner_text("p") == "ok"
            p.close()
            time.sleep(6)                          # the host idles between tasks
    finally:
        hosts.close_all()


FORM_PAGE = """<meta charset=utf-8><form method=post action=/apply enctype=multipart/form-data {form}>
<label for=n>First name *</label><input id=n name=n required {name}>
<label for=e>Email *</label><input id=e name=e type=email required value="{email}">
<label for=c>CV</label><input id=c name=c type=file>
<button type=submit>Submit application</button></form>{script}"""


@pytest.mark.skipif(not os.environ.get("JOBPIPE_BROWSER_CHANNEL") and os.name != "nt",
                    reason="needs a local browser")
def test_the_browsers_own_validation_is_read_as_not_sent(tmp_path: pathlib.Path):
    """A form the browser refuses to send shows only a tooltip, which is not in the page. The server counts the posts:
    «not sent» is said only when it got none, and a form that was sent and cleared stays unknown."""
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    from jobpipe.worker.appliers import Applier, ApplyError, load_appliers
    from jobpipe.worker.page import PlaywrightPage

    wipe = "<script>document.querySelector('button').addEventListener('click',()=>{n.value=''})</script>"
    own = ("<script>document.forms[0].addEventListener('submit',ev=>{ev.preventDefault();"
           "fetch('/apply',{method:'POST',body:'x'}).then(()=>{ev.target.reset();ev.target.checkValidity()})})</script>")
    pages = {
        "/empty": FORM_PAGE.format(form="", name="", email="a@example.com", script=""),
        "/bad": FORM_PAGE.format(form="", name="value=A", email="not-an-address", script=""),
        "/wiped": FORM_PAGE.format(form="", name="value=A", email="a@example.com", script=wipe),
        "/novalidate": FORM_PAGE.format(form="novalidate", name="", email="a@example.com", script=""),
        "/reset": FORM_PAGE.format(form="", name="value=A", email="a@example.com", script=own),
    }
    posts = []

    class Site(BaseHTTPRequestHandler):
        def _send(self, body):
            data = body.encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            self._send(pages.get(self.path, ""))

        def do_POST(self):
            self.rfile.read(int(self.headers.get("Content-Length") or 0))
            posts.append(self.path)
            self._send("<h1>Thanks so much for applying</h1>")

        def log_message(self, *a):
            pass

    os.environ.setdefault("JOBPIPE_BROWSER_CHANNEL", "msedge")
    server = ThreadingHTTPServer(("127.0.0.1", 0), Site)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    cfg = load_appliers(pathlib.Path(__file__).parents[1] / "config.example" / "appliers.yaml").platforms["generic"]
    page = PlaywrightPage(tmp_path / "p", headless=True)
    page._pause = lambda *a: None
    page.wait = lambda s: page._page.wait_for_timeout(min(s, 0.2) * 1000)

    def run(path):
        posts.clear()
        page.goto(f"http://127.0.0.1:{server.server_port}{path}")
        a = Applier(cfg, page)
        a.scan()
        try:
            return a, a.submit()
        except ApplyError as e:
            return a, str(e)

    try:
        a, said = run("/empty")
        assert "required fields still empty" in said and "First name" in said and "Email" not in said
        assert not getattr(a, "clicked", False) and posts == []
        a, said = run("/bad")
        assert "form was refused" in said and "Email" in said and posts == []
        a, said = run("/wiped")                         # emptied between the last look and the send
        assert "form was refused" in said and "First name" in said and a.rejected and posts == []
        assert run("/novalidate")[1] is True and posts == ["/apply"]      # the browser does not check: the site decides
        a, said = run("/reset")                         # sent, then cleared: the empty fields prove nothing
        assert said is False and posts == ["/apply"] and not getattr(a, "rejected", False)
    finally:
        page.close()
        server.shutdown()
