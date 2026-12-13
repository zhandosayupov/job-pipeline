"""A closed browser's profile stays locked until it has exited (worker/page.py, BrowserHosts); no browser needed."""
import time

from jobpipe.worker.page import BrowserHosts


class SlowToExit(BrowserHosts):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.locked: set[str] = set()

    def _host(self, profile, ready, stop):
        if profile.name in self.locked:
            ready.put(RuntimeError("Failed to launch the browser process"))
            return
        self.locked.add(profile.name)
        ready.put("ws://127.0.0.1:1/devtools")
        stop.wait()
        time.sleep(0.3)                       # the browser takes a moment to flush the profile and exit
        self.locked.discard(profile.name)


def test_a_new_browser_waits_for_the_closed_one_to_exit(tmp_path):
    hosts = SlowToExit(tmp_path, idle_close_s=0)
    hosts.acquire("hh")
    hosts.release("hh")
    time.sleep(0.02)
    url, profile = hosts.acquire("hh")        # closes the idle one, then starts a new one
    assert profile == tmp_path / "hh"
    hosts.close_all()
