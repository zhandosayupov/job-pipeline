"""ADR 0031: the free local solver is tried first, the owner's window is the fallback.
ADR 0036: which captcha it is, and the owner's wait for a challenge that comes up after the click."""
import time

import pytest

from jobpipe.adapters.captcha import ChallengerSolver
from jobpipe.worker import system
from jobpipe.worker.agent import Worker, WorkerCfg
from jobpipe.worker.appliers import Applier, load_appliers
from jobpipe.worker.page import PlaywrightPage as BrowserPage
from jobpipe.worker.sitecheck import captcha_kind

from .conftest import REPO

CFG = load_appliers(REPO / "config.example" / "appliers.yaml").platforms["greenhouse"]


class Page:
    """A captcha that clears itself after `after` solver attempts."""

    def __init__(self, after):
        self.after, self.attempts, self.shown, self.hidden = after, 0, 0, 0

    def html(self):
        return "<div class='h-captcha'></div>" if self.attempts < self.after else "<form></form>"

    def challenge_visible(self):
        return self.attempts < self.after

    def show(self):
        self.shown += 1

    def hide(self):
        self.hidden += 1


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


class El:
    def __init__(self, value=""):
        self.value = value

    def input_value(self):
        return self.value


class Box:
    checked = "false"

    def __init__(self, pw):
        self.pw = pw

    def count(self):
        return self.pw.frames

    def is_visible(self):
        return True

    def click(self, timeout=0):
        self.pw.clicks += 1
        if self.checked == "true":            # a checked box unchecks on click, as the widget does
            self.checked = "false"
            self.pw.token = ""


class PW:
    """A page with a visible reCAPTCHA anchor frame; `token` is the granted response."""

    def __init__(self, token="", frames=1):
        self.token, self.frames, self.clicks = token, frames, 0
        self.box = Box(self)

    def locator(self, sel):
        els = [El(self.token)] if sel == "#g-recaptcha-response" else []
        return type("L", (), {"all": lambda self: els})()

    def frame_locator(self, sel):
        return self

    def get_attribute(self, name):
        return self.box.checked


class Realish:
    def __init__(self, pw):
        self._pw = pw

    def playwright_page(self):
        return self._pw


def test_a_solved_widget_is_not_clicked_again():
    """Dec 2026 logs: 'clicked #recaptcha-anchor' every 11 s for an hour. The frame stays visible
    after the check passes, so the loop took it for an unsolved challenge and unchecked it."""
    from jobpipe.adapters.captcha import widget_solved

    pw = PW(token="03AFcWeA")
    assert widget_solved(pw) and widget_solved(PW()) is False
    assert ChallengerSolver(Realish(pw), wait_s=0).solve() is True and pw.clicks == 0
    pw.box.checked = "true"
    assert widget_solved(pw)


def test_markers_in_the_html_do_not_outvote_the_screen():
    """The page still carries the widget markup after solving: on the real browser only what is on
    the screen decides, so the worker moves on to the submit."""
    cfg = CFG.model_copy(update={"captcha_markers": ["g-recaptcha"]})
    solved = Page(after=0)
    assert Applier(cfg, solved).captcha() is False
    open_ = Page(after=10**9)
    open_.html = lambda: "<div class='g-recaptcha' data-sitekey='x'></div>"
    assert Applier(cfg, open_).captcha() is True


# --- ADR 0036: which captcha it is ------------------------------------------------------------------------------


@pytest.mark.parametrize("where, kind", [
    ("https://newassets.hcaptcha.com/captcha/v1/abc/static/hcaptcha.html#frame=challenge&id=1", "hcaptcha"),
    ("https://www.google.com/recaptcha/api2/bframe?hl=en&v=x&k=y", "recaptcha"),
    ("https://www.recaptcha.net/recaptcha/enterprise/anchor?ar=1", "recaptcha"),
    ("https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/b/turnstile/if/ov2/av0/rcv/0x4/normal",
     "turnstile"),
    ('<div class="cf-turnstile" data-sitekey="k"></div>', "turnstile"),
    ("<html><title>Just a moment...</title><div class='cf-turnstile'></div></html>", "cloudflare"),  # embeds Turnstile
    ('<div class="g-recaptcha" data-sitekey="k"></div>', "recaptcha"),
    ('<div class="h-captcha" data-sitekey="k"></div>', "hcaptcha"),
    ("https://smartcaptcha.yandexcloud.net/captcha.html", "smartcaptcha"),
    ("https://geo.captcha-delivery.com/captcha/?initialCid=x", "datadome"),
    ("<p>Please complete the verification challenge</p>", "unknown"),         # only the wording says it
    ("", "unknown"),
])
def test_which_captcha_it_is(where, kind):
    assert captcha_kind(where) == kind


def test_the_frame_the_person_sees_is_asked_before_the_page():
    """Lever loads an invisible hCaptcha and Ashby an invisible reCAPTCHA on every form: they must not name the
    challenge that is actually on the screen."""
    page = ('<div class="h-captcha" data-size="invisible"></div>'
            '<script src="https://www.google.com/recaptcha/enterprise.js"></script>')
    turnstile = "https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/b/turnstile/if/ov2/av0/x"
    assert captcha_kind(turnstile, page) == "turnstile"
    assert captcha_kind("", page) == "hcaptcha"                  # no frame to ask: the page's own markup


class Frame:
    def __init__(self, src, width=400, height=580, visible=True):
        self.src, self.width, self.height, self.visible = src, width, height, visible

    def is_visible(self):
        return self.visible

    def get_attribute(self, name):
        return self.src

    def bounding_box(self):
        return {"width": self.width, "height": self.height}


class Screen:
    """The Playwright page as far as the challenge check looks at it: its iframes, no granted token."""

    def __init__(self, *frames):
        self.frames = frames

    def locator(self, selector):
        if selector.startswith("iframe["):
            frames = self.frames
            return type("Frames", (), {"count": lambda self: len(frames), "nth": lambda self, i: frames[i]})()
        return type("None_", (), {"all": lambda self: []})()

    def frame_locator(self, selector):
        return type("Unchecked", (), {"locator": lambda self, sel: type(
            "Box", (), {"get_attribute": lambda self, name: "false"})()})()


def test_the_real_page_names_the_challenge_on_the_screen():
    page = BrowserPage.__new__(BrowserPage)
    anchor = "https://www.google.com/recaptcha/api2/anchor?k=1"
    badge = "https://www.google.com/recaptcha/enterprise/anchor?k=1&size=invisible"
    page._page = Screen(Frame(badge, 256, 60), Frame(anchor, 304, 78))
    assert page.challenge_visible() and page.challenge_kind() == "recaptcha"
    hcaptcha = "https://newassets.hcaptcha.com/captcha/v1/h/static/hcaptcha.html#frame=challenge"
    page._page = Screen(Frame(badge, 256, 60), Frame(hcaptcha))          # an invisible reCAPTCHA next to it
    assert page.challenge_kind() == "hcaptcha"
    page._page = Screen(Frame(hcaptcha, visible=False), Frame(badge, 256, 60), Frame(hcaptcha, 90, 40))
    assert not page.challenge_visible() and page.challenge_kind() is None   # hidden, a badge, a speck: no challenge


def test_the_applier_remembers_which_captcha_it_met():
    cfg = CFG.model_copy(update={"captcha_markers": ["h-captcha"]})
    a = Applier(cfg, Page(after=10**9))
    assert a.captcha_kind is None and a.captcha() and a.captcha_kind == "hcaptcha"      # from the page's markup

    class Seen(Page):                                         # the real browser answers from the frame on screen
        def challenge_kind(self):
            return "turnstile"

    b = Applier(cfg, Seen(after=10**9))
    assert b.captcha() and b.captcha_kind == "turnstile"
    assert not Applier(cfg, Page(after=0)).captcha()                                    # nothing there: no kind


# --- ADR 0036: the owner's wait for a challenge after the click -------------------------------------------------




def owner_wait(answers, cfg=None, began_ago=0.0):
    """`Worker._owner_solves` over a page whose `poll()` answers come from `answers` ("captcha" until he passes it)."""
    page, core, asked = Page(after=10**9), Core(), []
    w = Worker(cfg or WorkerCfg(core_url="http://x", token="t", captcha_wait_s=60), {}, core, lambda p: page,
               sleep=lambda s: None)
    w._began = time.monotonic() - began_ago
    applier = Applier(CFG, page)
    applier.captcha_kind = "hcaptcha"
    queue = iter(answers)

    def poll():
        asked.append(1)
        answer = next(queue)
        if isinstance(answer, Exception):
            raise answer
        return answer

    return w._owner_solves(applier, {"url": "https://x/job"}, poll), core, page, asked


def test_the_owner_passes_a_challenge_after_the_click():
    ok, core, page, asked = owner_wait(["captcha", "captcha", "unknown"])
    assert ok and len(asked) == 3 and page.shown == 1 and page.hidden == 1
    assert core.beats == [{"captcha": "https://x/job", "captcha_kind": "hcaptcha",
                           "state": "waiting for the owner to solve a captcha (hcaptcha, after the click)"}]


def test_a_challenge_nobody_passes_gives_up_after_the_wait_and_takes_the_window_away():
    ok, _core, page, asked = owner_wait(["captcha"] * 99)               # captcha_wait_s=60: six looks of 10 s
    assert not ok and len(asked) == 6 and page.shown == 1 and page.hidden == 1


def test_nobody_at_the_laptop_after_the_click_is_not_waited_for(monkeypatch):
    monkeypatch.setattr(system, "idle_seconds", lambda: 3600.0)
    ok, core, page, asked = owner_wait(["captcha"])
    assert not ok and core.beats == [] and page.shown == 0 and asked == []


def test_the_wait_never_outlives_the_tasks_lease():
    """The VM takes a task back 600 s after leasing it: a late pass would be a «stale» result and the same job
    would be filled and sent again."""
    cfg = WorkerCfg(core_url="http://x", token="t")                     # captcha_wait_s=300
    ok, _core, _page, asked = owner_wait(["captcha"] * 99, cfg, began_ago=400)
    assert not ok and len(asked) == 14                                  # 540 - 400 = 140 s, not 300
    ok, core, page, asked = owner_wait(["captcha"], cfg, began_ago=520)
    assert not ok and core.beats == [] and page.shown == 0 and asked == []     # 20 s left: not worth a window


def test_a_poll_that_hits_a_navigation_hands_back_to_the_outcome_check():
    """He passed it and the site took the form: the page is navigating while we read it. Reading is all the poll
    does, so the usual outcome check goes on (and fails the safe way, «clicked, not confirmed», if it cannot)."""
    ok, _core, page, _asked = owner_wait([RuntimeError("Page.content: the page is navigating")])
    assert ok and page.hidden == 1


class MissingCheckbox:
    """A page without the checkbox frames: Playwright's `get_attribute` waits its whole default timeout for them."""

    def __init__(self):
        self.timeouts = []

    def locator(self, selector):
        return type("Tokens", (), {"all": lambda self: []})()

    def frame_locator(self, selector):
        probe = self

        class Box:
            def get_attribute(self, name, timeout=30000):          # 30 s is Playwright's default
                probe.timeouts.append(timeout)
                raise TimeoutError("Locator.get_attribute: Timeout exceeded")

        return type("Frame", (), {"locator": lambda self, box: Box()})()


def test_the_solved_check_does_not_wait_for_a_missing_checkbox():
    """Live 2026-12-12: the challenge's own frame has no checkbox, and Playwright waited 30 s per provider for it:
    60 s for each look at the page, in every poll of the captcha wait (the first live run took 74 s to notice)."""
    from jobpipe.adapters.captcha import widget_solved

    page = MissingCheckbox()
    assert widget_solved(page) is False
    assert len(page.timeouts) == 2 and max(page.timeouts) <= 1000


def test_a_kind_seen_earlier_is_kept_when_the_page_has_moved_on():
    """He passed the challenge between two looks: the thank-you page names no captcha, the one before did."""
    cfg = CFG.model_copy(update={"captcha_markers": ["h-captcha"]})
    a = Applier(cfg, Page(after=10**9))
    assert a.captcha() and a.captcha_kind == "hcaptcha"
    a.page = Page(after=0)                                          # "<form></form>": no captcha in it
    assert a._note_captcha() == "hcaptcha" and a.captcha_kind == "hcaptcha"
    assert Applier(cfg, Page(after=0))._note_captcha() == "unknown"        # nothing seen before: unknown
