"""The browser as the worker sees it. Appliers only talk to `Page`, so they are tested with a fake page
on HTML fixtures; `PlaywrightPage` is the real one (optional dependency group `worker`).

The browser runs with a dedicated persistent profile per platform (profiles/<platform>/), logged in by
the owner once. No stealth patches, no fingerprint changes, no proxies (ADR 0012).

Modes:
  offscreen (default) a normal, headed Edge whose window sits outside the screen: the owner's screen,
                      cursor and focus are never touched, and sites see an ordinary browser.
                      `show()` brings the window onto the screen when the owner must act (a captcha),
                      `hide()` sends it back.
  visible             a normal window (logins, debugging)
  headless            no window at all (scans in CI-like setups)
Typing and clicking go at a person's pace: characters one by one with uneven delays, short pauses
between fields, the field scrolled into view and the mouse moved onto it before a click.
"""
from __future__ import annotations

import os
import random
from pathlib import Path
from typing import Protocol

OFFSCREEN = (-32000, -32000)
ONSCREEN = {"left": 80, "top": 60, "width": 1280, "height": 900}
TYPE_MAX = 400        # longer texts (a cover letter) are pasted at once, as a person would paste them


class Page(Protocol):
    def goto(self, url: str) -> None: ...
    def html(self) -> str: ...
    def url(self) -> str: ...
    def fill(self, key: str, value: str) -> None: ...
    def choose(self, key: str, option: str, kind: str) -> None: ...     # select / radio / checkbox
    def upload(self, key: str, path: str) -> None: ...
    def click(self, selector: str) -> None: ...
    def exists(self, selector: str) -> bool: ...
    def screenshot(self, path: str) -> None: ...
    def wait(self, seconds: float) -> None: ...
    def close(self) -> None: ...


def quiet_profile(profile_dir: Path) -> None:
    """Turn off the browser's own popups in a worker profile: the "translate this page?" bubble
    (Edge offers it whenever the page language differs from the UI language) would cover the form."""
    import json

    prefs_path = profile_dir / "Default" / "Preferences"
    prefs_path.parent.mkdir(parents=True, exist_ok=True)
    try:
        prefs = json.loads(prefs_path.read_text(encoding="utf-8")) if prefs_path.exists() else {}
    except (ValueError, OSError):
        return                                       # a profile being written by a running browser
    translate = prefs.setdefault("translate", {})
    if translate.get("enabled") is False:
        return
    translate["enabled"] = False
    prefs.setdefault("translate_site_blacklist_with_time", {})
    prefs_path.write_text(json.dumps(prefs), encoding="utf-8")


def human_pause(rng: random.Random, lo: float = 0.4, hi: float = 1.6) -> float:
    """A pause in seconds, skewed towards the short end like a person's."""
    return round(lo + (hi - lo) * rng.random() ** 2, 2)


class PlaywrightPage:
    """Edge/Chromium through Playwright, one persistent context per platform. Started per task, closed after."""

    def __init__(self, profile_dir: Path, headless: bool = False, timeout_ms: int = 30000,
                 mode: str | None = None, rng: random.Random | None = None):
        from playwright.sync_api import sync_playwright  # optional dependency: uv sync --group worker

        self.mode = mode or ("headless" if headless else "offscreen")
        self.rng = rng or random.Random()
        self._pw = sync_playwright().start()
        profile_dir.mkdir(parents=True, exist_ok=True)
        quiet_profile(profile_dir)
        # JOBPIPE_BROWSER_CHANNEL=msedge (or chrome) uses the browser installed on the laptop instead of
        # Playwright's bundled Chromium, e.g. when the bundled one cannot start on this Windows build.
        channel = os.environ.get("JOBPIPE_BROWSER_CHANNEL") or None
        args = [f"--window-position={OFFSCREEN[0]},{OFFSCREEN[1]}"] if self.mode == "offscreen" else []
        args.append("--disable-features=Translate,TranslateUI,msEdgeTranslate")   # no translate bubble
        self._ctx = self._pw.chromium.launch_persistent_context(
            str(profile_dir), headless=self.mode == "headless", channel=channel, args=args,
            viewport={"width": 1280, "height": 860}, no_viewport=False)
        self._ctx.set_default_timeout(timeout_ms)
        self._page = self._ctx.pages[0] if self._ctx.pages else self._ctx.new_page()

    # --- window ------------------------------------------------------------------------------

    def _bounds(self, bounds: dict) -> None:
        cdp = self._ctx.new_cdp_session(self._page)
        win = cdp.send("Browser.getWindowForTarget")["windowId"]
        cdp.send("Browser.setWindowBounds", {"windowId": win, "bounds": {"windowState": "normal"}})
        cdp.send("Browser.setWindowBounds", {"windowId": win, "bounds": bounds})

    def show(self) -> None:
        """Bring the window onto the screen (the owner has to solve something)."""
        if self.mode == "offscreen":
            self._bounds(ONSCREEN)
            self._page.bring_to_front()

    def hide(self) -> None:
        if self.mode == "offscreen":
            self._bounds({"left": OFFSCREEN[0], "top": OFFSCREEN[1]})

    # --- pace ---------------------------------------------------------------------------------

    def _pause(self, lo: float = 0.4, hi: float = 1.6) -> None:
        self._page.wait_for_timeout(int(human_pause(self.rng, lo, hi) * 1000))

    def _approach(self, loc) -> None:
        """Scroll the element into view and move the mouse onto it, as a person reaches for a field."""
        loc.scroll_into_view_if_needed()
        box = loc.bounding_box()
        if box:
            x = box["x"] + box["width"] * (0.3 + 0.4 * self.rng.random())
            y = box["y"] + box["height"] * (0.3 + 0.4 * self.rng.random())
            self._page.mouse.move(x, y, steps=self.rng.randint(8, 20))
        self._pause(0.15, 0.6)

    # --- Page ---------------------------------------------------------------------------------

    def goto(self, url: str) -> None:
        self._page.goto(url, wait_until="domcontentloaded")
        self._pause(1.0, 3.0)                       # read the page before touching it

    def html(self) -> str:
        return self._page.content()

    def url(self) -> str:
        return self._page.url

    def fill(self, key: str, value: str) -> None:
        loc = self._page.locator(key).first
        self._approach(loc)
        loc.click()
        loc.fill("")
        if len(value) > TYPE_MAX:
            loc.fill(value)                         # pasted
        else:
            for ch in value:                        # typed, at an uneven pace
                loc.press_sequentially(ch, delay=0)
                self._page.wait_for_timeout(int(35 + 110 * self.rng.random() ** 2))
        self._pause()

    def choose(self, key: str, option: str, kind: str) -> None:
        if kind == "select":
            loc = self._page.locator(key).first
            self._approach(loc)
            loc.select_option(label=option)
        elif kind == "radio":
            loc = self._page.get_by_label(option, exact=True).first
            self._approach(loc)
            loc.check()
        else:
            loc = self._page.locator(key).first
            self._approach(loc)
            (loc.check if option.lower() in ("yes", "true", "да", "on") else loc.uncheck)()
        self._pause()

    def upload(self, key: str, path: str) -> None:
        self._page.locator(key).first.set_input_files(path)
        self._pause(1.0, 2.5)

    def click(self, selector: str) -> None:
        loc = self._page.locator(selector).first
        self._approach(loc)
        loc.click(delay=self.rng.randint(40, 140))   # press and release, not an instant click

    def challenge_visible(self) -> bool:
        """A captcha a person has to solve is on the screen: a visible challenge frame (reCAPTCHA,
        hCaptcha, Turnstile) of real size. Invisible widgets and the reCAPTCHA badge do not count."""
        frames = self._page.locator("iframe[src*='recaptcha'], iframe[src*='hcaptcha'], "
                                    "iframe[src*='challenges.cloudflare.com']")
        for i in range(frames.count()):
            f = frames.nth(i)
            try:
                if not f.is_visible():
                    continue
                src = (f.get_attribute("src") or "").lower()
                box = f.bounding_box() or {}
            except Exception:
                continue
            if "size=invisible" in src or box.get("width", 0) < 100 or box.get("height", 0) < 60:
                continue                             # the badge / an invisible widget
            return True
        return False

    def exists(self, selector: str) -> bool:
        return self._page.locator(selector).count() > 0

    def screenshot(self, path: str) -> None:
        self._page.screenshot(path=path, full_page=True)

    def wait(self, seconds: float) -> None:
        self._page.wait_for_timeout(int(seconds * 1000 * (0.8 + 0.5 * self.rng.random())))

    def close(self) -> None:
        self._ctx.close()
        self._pw.stop()
