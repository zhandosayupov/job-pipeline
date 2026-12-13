"""The worker's Edge windows: raised above the owner's apps without taking the focus, and never left flashing orange.

2026-12-13: two taskbar buttons stayed orange for hours. Windows does not let a background process take the
foreground, so every tab the worker opened or brought to the front only made its hidden window «ask for
attention»; and the window shown for a captcha stayed behind whatever the owner was using."""
import sys
import types

import pytest

from jobpipe.worker import system
from jobpipe.worker.page import OFFSCREEN, ONSCREEN
from jobpipe.worker.page import PlaywrightPage as BrowserPage

SHOWN = (101, "Software Engineer - Microsoft​ Edge", (80, 60, 1360, 942))          # the worker's, on the screen
HIDDEN = (102, "My Profile - Jobicy and 5 more pages - Microsoft​ Edge", (-26214, -26214, -24918, -25332))
OWNERS = (103, "New tab - Microsoft​ Edge", (-7, -7, 1927, 1032))                   # the owner's own, maximized


class Desktop:
    """The Windows calls, replaced: which windows exist, which are top-most, whose flash was cleared."""

    def __init__(self, monkeypatch, *windows, topmost=()):
        self.windows, self.topmost, self.flash_cleared = list(windows), set(topmost), []
        monkeypatch.setattr(system, "_edge_windows", lambda: list(self.windows))
        monkeypatch.setattr(system, "_is_topmost", lambda h: h in self.topmost)
        monkeypatch.setattr(system, "_set_topmost", self._set_topmost)
        monkeypatch.setattr(system, "_stop_flash", self.flash_cleared.append)

    def _set_topmost(self, hwnd, on):
        (self.topmost.add if on else self.topmost.discard)(hwnd)


def test_the_window_at_the_shown_corner_goes_on_top_and_nothing_else_is_touched(monkeypatch):
    desk = Desktop(monkeypatch, SHOWN, HIDDEN, OWNERS)
    assert system.raise_window(ONSCREEN["left"], ONSCREEN["top"]) == 1
    assert desk.topmost == {101} and desk.flash_cleared == [101]          # not the hidden one, never the owner's


def test_the_taskbar_is_calmed_for_hidden_windows_only(monkeypatch):
    desk = Desktop(monkeypatch, SHOWN, HIDDEN, OWNERS, topmost={102})       # a window that was shown once, then hidden
    assert system.calm_taskbar() == 1
    assert desk.topmost == set() and desk.flash_cleared == [102]
    assert system.calm_taskbar() == 1 and desk.flash_cleared == [102, 102]     # cheap and repeatable


def test_show_raises_the_window_by_hand_and_hide_calms_the_taskbar(monkeypatch):
    calls = []
    page = BrowserPage.__new__(BrowserPage)
    page.mode = "offscreen"
    page._bounds = lambda b: calls.append(("bounds", b))
    page._page = types.SimpleNamespace(bring_to_front=lambda: calls.append("tab"))
    monkeypatch.setattr(system, "raise_window", lambda left, top: calls.append(("raise", left, top)))
    monkeypatch.setattr(system, "calm_taskbar", lambda: calls.append("calm"))
    page.show()
    assert calls == [("bounds", ONSCREEN), "tab", ("raise", 80, 60)]
    calls.clear()
    page.hide()
    assert calls == [("bounds", {"left": OFFSCREEN[0], "top": OFFSCREEN[1]}), "calm"]
    calls.clear()
    page.mode = "visible"                                                  # a normal window: nothing to hide or raise
    page.show()
    page.hide()
    assert calls == []


@pytest.mark.skipif(sys.platform == "win32", reason="the Windows calls are real there; the live check covers them")
def test_other_platforms_have_no_windows_to_calm():
    assert system._edge_windows() == [] and system.raise_window(80, 60) == 0 and system.calm_taskbar() == 0
