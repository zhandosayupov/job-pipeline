"""One browser per profile, tasks in tabs: needs Playwright and a browser (the laptop worker), skipped in CI."""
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
