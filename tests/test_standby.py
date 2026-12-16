"""The laptop's standby, a closed browser, and the one-line errors the owner reads (2026-12-13)."""
from __future__ import annotations

import pytest

from jobpipe.worker import system
from jobpipe.worker.agent import _failed_submit
from jobpipe.worker.errors import BROWSER_LOST, browser_lost, plain_error
from jobpipe.worker.page import PlaywrightPage


def _named(name, message=""):
    return type(name, (Exception,), {})(message)


# --- errors in plain words ----------------------------------------------------------------------------------------


def test_plain_error_is_one_line_without_the_call_log():
    e = _named("TimeoutError", 'Locator.get_attribute: Timeout 30000ms exceeded.\nCall log:\n  - waiting for "x"')
    assert plain_error(e) == "TimeoutError: Locator.get_attribute: Timeout 30000ms exceeded."
    assert plain_error(RuntimeError("")) == "RuntimeError"
    assert len(plain_error(ValueError("x " * 400))) == 200


@pytest.mark.parametrize("error, lost", [
    (_named("TargetClosedError", "anything"), True),
    (RuntimeError("Page.goto: Target page, context or browser has been closed"), True),
    (RuntimeError("connect_over_cdp: Call log:\n  - <ws disconnected> ws://127.0.0.1:64580/x code=1006"), True),
    (RuntimeError("Page crashed"), True),
    (_named("TimeoutError", "Page.goto: Timeout 30000ms exceeded."), False),
    (RuntimeError("Execution context was destroyed, most likely because of a navigation"), False),
])
def test_a_lost_browser_is_told_from_an_ordinary_error(error, lost):
    assert browser_lost(error) is lost
    assert (plain_error(error) == BROWSER_LOST) is lost


def test_a_submit_that_lost_its_browser_sent_nothing_only_before_the_click():
    gone = _named("TargetClosedError", "Target page, context or browser has been closed")
    assert _failed_submit(gone, clicking=False) == {"clicked": False, "error": BROWSER_LOST, "infra": True}
    # after the click the outcome is unknown, as with any other error
    assert _failed_submit(gone, clicking=True) == {"clicked": True, "confirmed": False, "error": BROWSER_LOST}
    slow = _named("TimeoutError", "Page.goto: Timeout 30000ms exceeded.\nCall log:\n  - x")
    assert _failed_submit(slow, clicking=False) == {"clicked": False,
                                                    "error": "TimeoutError: Page.goto: Timeout 30000ms exceeded."}


# --- the machine stays awake while a task runs --------------------------------------------------------------------


def test_the_machine_is_held_awake_for_the_task_and_released_after_it(monkeypatch):
    calls = []
    monkeypatch.setattr(system, "_set_execution_state", lambda flags: calls.append(flags) or 0x80000000)
    with system.keep_awake():
        assert calls == [system._ES_CONTINUOUS | system._ES_SYSTEM_REQUIRED]
    assert calls[-1] == system._ES_CONTINUOUS and len(calls) == 2
    with pytest.raises(RuntimeError), system.keep_awake():              # a task that blows up releases it too
        raise RuntimeError("task failed")
    assert calls[-1] == system._ES_CONTINUOUS and len(calls) == 4


def test_where_the_request_is_not_available_nothing_is_released(monkeypatch):
    calls = []
    monkeypatch.setattr(system, "_set_execution_state", lambda flags: (calls.append(flags), 0)[1])
    with system.keep_awake():
        pass
    assert len(calls) == 1                                                  # asked once, nothing to give back


# --- a Recruitee checkbox: the input is one pixel wide, its label sits next to it ----------------------------------


class _Found:
    def __init__(self, els):
        self.els = els

    def count(self):
        return len(self.els)

    @property
    def first(self):
        return self.els[0] if self.els else _Found([])


class _Label:
    def __init__(self, box):
        self.box, self.clicks = box, []

    def click(self, position=None, timeout=None):
        self.clicks.append(position)
        if self.box.label_works:
            self.box.checked = not self.box.checked


class _Button:
    def __init__(self, state):
        self.state, self.clicks = state, 0

    def count(self):
        return 1

    def get_attribute(self, name, timeout=None):
        return self.state

    def click(self, timeout=None):
        self.clicks += 1


class _Input:
    """The <input> as the live Recruitee form (companiongroupltd.recruitee.com) showed it: visible, 1x1 px."""

    def __init__(self, *, label=True, label_works=True, forced_works=True, button=None, checked=False):
        self.checked, self.label_works, self.forced_works = checked, label_works, forced_works
        self.label = _Label(self) if label else None
        self.button, self.calls = button, []

    def is_visible(self):
        return True

    def is_checked(self):
        return self.checked

    def _press(self, on, force):
        self.calls.append(("check" if on else "uncheck", force))
        if not force:
            raise _named("TimeoutError",
                         "Locator.check: Timeout 5000ms exceeded.\nCall log:\n  - <label> intercepts pointer events")
        if not self.forced_works:
            raise _named("TimeoutError", "Locator.check: Timeout 3000ms exceeded.")
        self.checked = on

    def check(self, force=False, timeout=None):
        self._press(True, force)

    def uncheck(self, force=False, timeout=None):
        self._press(False, force)

    def get_attribute(self, name, timeout=None):
        return "radix-:r5:" if name == "id" else None

    def locator(self, selector):
        if "button[@role='checkbox']" in selector:
            return _Found([self.button] if self.button else [])
        assert selector.startswith("xpath=ancestor::label"), selector          # no other lookups
        return _Found([])


class _Page:
    def __init__(self, box):
        self.box = box

    def locator(self, selector):
        assert selector == 'label[for="radix-:r5:"]'
        return _Found([self.box.label] if self.box.label else [])


def _page_with(box):
    page = PlaywrightPage.__new__(PlaywrightPage)
    page._page = _Page(box)
    return page


def test_a_checkbox_under_its_label_is_ticked_through_the_label():
    """check() is refused («<label> intercepts pointer events») and the fallback used to wait 30 s for a label
    around the input: 4 failed fills on 2026-12-13."""
    box = _Input()
    _page_with(box)._tick(box, True)
    assert box.checked and box.calls == [("check", False)]                  # no forced click: the label did it
    assert box.label.clicks == [{"x": 4, "y": 4}]                          # at its edge: a link in it is not hit


def test_a_box_is_unticked_through_the_label_too_and_left_alone_when_already_right():
    on = _Input(checked=True)
    _page_with(on)._tick(on, False)
    assert not on.checked and len(on.label.clicks) == 1
    right = _Input(checked=True)
    _page_with(right)._tick(right, True)
    assert right.checked and right.label.clicks == []                       # already ticked: not clicked again


def test_without_a_label_the_input_itself_is_pressed():
    box = _Input(label=False)
    _page_with(box)._tick(box, True)
    assert box.checked and box.calls == [("check", False), ("check", True)]


def test_a_box_nothing_can_tick_fails_at_once_with_the_first_error():
    box = _Input(label_works=False, forced_works=False)
    with pytest.raises(Exception, match="Timeout 5000ms exceeded"):         # not after 30 s of waiting
        _page_with(box)._tick(box, True)
    assert not box.checked


def test_ashbys_radix_button_is_still_clicked_and_not_the_label():
    off, on = _Button("false"), _Button("true")
    box = _Input(button=off)
    _page_with(box)._tick(box, True)
    assert off.clicks == 1 and box.label.clicks == []
    box = _Input(button=on)
    _page_with(box)._tick(box, True)
    assert on.clicks == 0                                                  # already on


# --- /status does not call a replaced task a failure ------------------------------------------------------------


def test_status_skips_the_tasks_that_a_newer_one_replaced(conn, clock, queue_cfg):
    """On 2026-12-13 /status said «dead-задачи 88»: 47 of them were scans and fills replaced on purpose."""
    from jobpipe.bot.status import needs_human_counts
    from jobpipe.services.queue import Queue

    q = Queue(conn, clock, queue_cfg)
    for i, why in enumerate(["superseded by a newer scan", "superseded by a newer fill attempt",
                             "lease expired 3 times: the runner died mid-task", "company application limit"]):
        task_id, _created = q.enqueue("scan.web", {"n": i}, idempotency_key=f"k{i}")
        conn.execute("UPDATE tasks SET status = 'dead', last_error = ? WHERE id = ?", (why, task_id))
    assert needs_human_counts(conn)["task"] == 2
    assert {t.last_error for t in q.dead(10)} == {"company application limit",
                                                  "lease expired 3 times: the runner died mid-task"}
