"""ADR 0031: the free local solver is tried first, the owner's window is the fallback."""
from jobpipe.adapters.captcha import ChallengerSolver
from jobpipe.worker.agent import Worker, WorkerCfg
from jobpipe.worker.appliers import Applier, load_appliers

from .conftest import REPO

CFG = load_appliers(REPO / "config.example" / "appliers.yaml").platforms["greenhouse"]


class Page:
    """A captcha that clears itself after `after` solver attempts."""

    def __init__(self, after):
        self.after, self.attempts, self.shown = after, 0, 0

    def html(self):
        return "<div class='h-captcha'></div>" if self.attempts < self.after else "<form></form>"

    def challenge_visible(self):
        return self.attempts < self.after

    def show(self):
        self.shown += 1

    def hide(self):
        pass


class Solver:
    def __init__(self, page):
        self.page = page

    def solve(self):
        self.page.attempts += 1
        return True


class Core:
    def __init__(self):
        self.beats = []

    def heartbeat(self, info):
        self.beats.append(info)
        return {}


def wait(page, cfg=None, factory=Solver):
    core = Core()
    w = Worker(cfg or WorkerCfg(core_url="http://x", token="t"), {}, core, lambda p: page, sleep=lambda s: None,
               solver_factory=factory)
    return w._wait_captcha(Applier(CFG, page), {"url": "https://x/job"}), core, page


def test_solver_clears_it_and_the_window_stays_off_screen():
    ok, core, page = wait(Page(after=2))
    assert ok and page.attempts == 2 and page.shown == 0
    assert core.beats[0]["state"] == "captcha: trying the local solver"


def test_owner_window_is_the_fallback():
    ok, core, page = wait(Page(after=10**9))                # never clears
    assert not ok and page.shown == 1 and core.beats[-1]["state"] == "waiting for the owner to solve a captcha"
    ok, _core, page = wait(Page(after=1), WorkerCfg(core_url="http://x", token="t", solver="none"))
    assert not ok and page.attempts == 0 and page.shown == 1   # --solver none: the owner only, as before
    ok, _core, page = wait(Page(after=10**9), factory=lambda p: None)   # a fake page: no solver to drive
    assert not ok and page.shown == 1


def test_a_crashing_solver_is_left_to_the_owner():
    class Broken:
        def __init__(self, page):
            pass

        def solve(self):
            raise RuntimeError("no model")

    ok, _core, page = wait(Page(after=10**9), factory=Broken)
    assert not ok and page.shown == 1


def test_solver_needs_a_real_browser_page():
    assert ChallengerSolver(Page(after=1)).solve() is False
