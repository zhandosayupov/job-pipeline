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

import contextlib
import os
import random
import re
import time
from pathlib import Path
from typing import Protocol

from . import system
from .sitecheck import COOKIE_DECLINE, COOKIE_SAVE, COOKIE_SETTINGS, GONE_NET, GoneError, captcha_kind

OFFSCREEN = (-32000, -32000)
ONSCREEN = {"left": 80, "top": 60, "width": 1280, "height": 900}
_NONE_ANSWER = re.compile(r"^(?:n/?a|none|not applicable|did not take|no(?:ne)? taken|not taken)\.?$", re.I)
_NONE_OPTION = re.compile(r"did not take|do not recall|not applicable|^n/?a$|^none\b|not taken|prefer not|"
                          r"i have not|haven.t taken", re.I)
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
    def count(self, selector: str) -> int: ...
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
    """A random pause in seconds, anywhere between lo and hi (the owner's call, 2026-12-05: 0-2 s)."""
    return round(rng.uniform(lo, hi), 2)


class PlaywrightPage:
    """Edge/Chromium through Playwright, one persistent context per platform. Started per task, closed after."""

    def __init__(self, profile_dir: Path, headless: bool = False, timeout_ms: int = 30000,
                 mode: str | None = None, rng: random.Random | None = None):
        from playwright.sync_api import sync_playwright  # optional dependency: uv sync --group worker

        self.mode = mode or ("headless" if headless else "offscreen")
        self.rng = rng or random.Random()
        self.profile_dir = profile_dir
        self._pw = sync_playwright().start()
        profile_dir.mkdir(parents=True, exist_ok=True)
        quiet_profile(profile_dir)
        # JOBPIPE_BROWSER_CHANNEL=msedge (or chrome) uses the browser installed on the laptop instead of
        # Playwright's bundled Chromium, e.g. when the bundled one cannot start on this Windows build.
        channel = os.environ.get("JOBPIPE_BROWSER_CHANNEL") or None
        args = [f"--window-position={OFFSCREEN[0]},{OFFSCREEN[1]}"] if self.mode == "offscreen" else []
        args.append("--disable-features=Translate,TranslateUI,msEdgeTranslate")   # no translate bubble
        try:
            self._ctx = self._pw.chromium.launch_persistent_context(
                str(profile_dir), headless=self.mode == "headless", channel=channel, args=args,
                viewport={"width": 1280, "height": 860}, no_viewport=False)
            self._ctx.set_default_timeout(timeout_ms)
            self._page = self._ctx.pages[0] if self._ctx.pages else self._ctx.new_page()
        except BaseException:
            # A browser that does not start (the profile is open elsewhere, e.g. a `worker --login`) must not
            # leave Playwright running: its loop made every later start fail with "Sync API inside the
            # asyncio loop" until the worker was restarted (seen 2026-12-05: 167 failures from one).
            with contextlib.suppress(Exception):
                self._pw.stop()
            raise

    # --- window ------------------------------------------------------------------------------

    def _bounds(self, bounds: dict) -> None:
        cdp = self._ctx.new_cdp_session(self._page)
        win = cdp.send("Browser.getWindowForTarget")["windowId"]
        cdp.send("Browser.setWindowBounds", {"windowId": win, "bounds": {"windowState": "normal"}})
        cdp.send("Browser.setWindowBounds", {"windowId": win, "bounds": bounds})

    def show(self) -> None:
        """Bring the window onto the screen (the owner has to solve something): above the other windows, without
        taking the keyboard focus. Windows does not let a background process take the foreground, so what
        `bring_to_front` really did was leave the window behind the owner's apps with its taskbar button flashing
        orange for hours; the window is now raised by hand and the flash cleared (`system.raise_window`)."""
        if self.mode == "offscreen":
            self._bounds(ONSCREEN)
            self._page.bring_to_front()           # this task's tab becomes the one shown: the window is shared
            system.raise_window(ONSCREEN["left"], ONSCREEN["top"])

    def hide(self) -> None:
        if self.mode == "offscreen":
            self._bounds({"left": OFFSCREEN[0], "top": OFFSCREEN[1]})
            system.calm_taskbar()

    # --- pace ---------------------------------------------------------------------------------

    def _type(self, loc, text: str) -> None:
        """A fast typist: a word per call at 45-80 ms a key (130-220 wpm, uneven from word to word),
        a short breath between words now and then. One browser call per word, not two per character:
        over CDP the per-character round trips cost more than the typing itself."""
        for word in re.findall(r"\S+\s*|\s+", text):
            loc.press_sequentially(word, delay=self.rng.randint(45, 80))
            if self.rng.random() < 0.15:
                self._page.wait_for_timeout(self.rng.randint(120, 400))

    def _pause(self, lo: float = 0.0, hi: float = 2.0) -> None:
        self._page.wait_for_timeout(int(human_pause(self.rng, lo, hi) * 1000))

    def _approach(self, loc) -> None:
        """Scroll the element into view and move the mouse onto it, as a person reaches for a field.
        Inputs hidden behind styled controls (Lever radios, file inputs) are skipped: the action itself
        still works on them, only the reach does not."""
        try:
            if not loc.is_visible():
                return
            loc.scroll_into_view_if_needed(timeout=3000)
            box = loc.bounding_box()
        except Exception:
            return
        if box:
            x = box["x"] + box["width"] * (0.3 + 0.4 * self.rng.random())
            y = box["y"] + box["height"] * (0.3 + 0.4 * self.rng.random())
            self._page.mouse.move(x, y, steps=self.rng.randint(8, 20))
        self._pause(0.15, 0.6)

    # --- Page ---------------------------------------------------------------------------------

    last_status: int | None = None

    def goto(self, url: str) -> None:
        try:
            resp = self._page.goto(url, wait_until="domcontentloaded")
        except Exception as e:                      # a dead domain is a gone posting, not an incident
            if GONE_NET.search(str(e)):
                raise GoneError(f"site unreachable: {GONE_NET.search(str(e)).group(0)}") from e
            raise
        self.last_status = resp.status if resp is not None else None
        self.settle()
        self._pause(1.0, 3.0)                       # read the page before touching it
        self.decline_cookies()

    def settle(self, timeout_ms: int = 15000) -> None:
        """Wait until the page has loaded and its requests went quiet (single-page apps draw the form
        after their scripts load): best effort, a busy page is used as it is after the timeout."""
        for state in ("load", "networkidle"):
            try:
                self._page.wait_for_load_state(state, timeout=timeout_ms)
            except Exception:
                return

    def reload(self) -> None:
        resp = self._page.reload(wait_until="domcontentloaded")
        self.last_status = resp.status if resp is not None else self.last_status
        self.settle()
        self.decline_cookies()

    def _press(self, rx, roles: tuple[str, ...] = ("button", "link")) -> bool:
        for frame in [self._page, *[f for f in self._page.frames if f != self._page.main_frame]]:
            for role in roles:
                try:
                    btn = frame.get_by_role(role, name=rx).first
                    if btn.count() and btn.is_visible():
                        btn.click(timeout=3000)
                        self._pause(0.3, 0.8)
                        return True
                except Exception:
                    continue
        return False

    def decline_cookies(self) -> bool:
        """A cookie banner over the form makes clicks time out. The most private option it offers:
        reject / necessary only; else open its settings and save them as they are (optional cookies are
        off there by default). Banners appear late, so the applier calls this again before each step."""
        if self._press(COOKIE_DECLINE):
            return True
        # Settings only as a button: a "Cookie settings" LINK (Stripe's footer) left the job page, and the
        # submit then pressed the newsletter's «Continue» on that page (2026-12-05).
        if self._press(COOKIE_SETTINGS, roles=("button",)):
            self._press(COOKIE_DECLINE)             # some settings panels have "reject all" too
            return self._press(COOKIE_SAVE) or True
        return False

    def escape(self) -> None:
        """Close a picker (Ashby's calendar keeps the typed date after Escape, checked live)."""
        self._page.keyboard.press("Escape")
        self._pause(0.2, 0.5)

    def eval_json(self, script: str):
        """Run a read-only script in the page and return its JSON-able result (hh chat reading)."""
        return self._page.evaluate(script)

    def visible_text(self) -> str:
        try:
            return self._page.inner_text("body", timeout=5000)
        except Exception:
            return ""

    def visible(self, selector: str) -> bool:
        loc = self._page.locator(selector)
        return any(loc.nth(i).is_visible() for i in range(min(loc.count(), 5)))

    def _opened_options(self, card: str, option: str):
        """The entries of a custom dropdown (hh: the resumes in the response form), opened if they are not yet: one
        click on the card. The list is a popover outside the card, so the entries are looked up in the whole page."""
        opts = self._page.locator(option)
        if opts.count() == 0 or not opts.first.is_visible():
            self._page.locator(card).first.click(timeout=10000)
            with contextlib.suppress(Exception):          # a card with one resume may open nothing
                opts.first.wait_for(state="visible", timeout=3000)
        return opts

    def option_labels(self, card: str, option: str, title: str) -> list[str]:
        """Titles of the entries of a custom dropdown, in page order; [] when the card opens no list."""
        opts = self._opened_options(card, option)
        return [" ".join(opts.nth(i).locator(title).first.inner_text().split()) for i in range(opts.count())]

    def pick_option(self, card: str, option: str, title: str, index: int) -> str:
        """Choose entry `index` and return the title the card shows afterwards, for the caller to check."""
        self._opened_options(card, option).nth(index).click(timeout=8000)
        self._pause(0.8, 1.4)                  # the page animates the warning in or out after a choice
        return " ".join(self._page.locator(card).first.locator(title).first.inner_text().split())

    def html(self) -> str:
        return self._page.content()

    def url(self) -> str:
        return self._page.url

    def fill(self, key: str, value: str) -> None:
        loc = self._page.locator(key).first
        if not loc.is_visible() or loc.get_attribute("aria-hidden") == "true":
            # a hidden field (Lever's US-only EEO block), or a widget's shadow input (#city with
            # aria-hidden and tabindex=-1 behind a location picker: the click waited 30 s, 2026-12-06)
            return
        self._approach(loc)
        loc.click()
        loc.fill("")
        if len(value) > TYPE_MAX:
            loc.fill(value)                         # pasted
        else:
            self._type(loc, value)
        self._pause()

    def _open_options(self, key: str):
        loc = self._page.locator(key).first
        self._approach(loc)
        loc.click()
        self._page.wait_for_timeout(500)
        return loc

    def _visible_options(self, key: str | None = None) -> list:
        """Options of the list this field opened: the element its aria-controls / aria-owns names, else
        the visible listbox options on the page (never other questions' buttons or checkboxes)."""
        scope = None
        if key is not None:
            ref = self._page.locator(key).first.evaluate(
                "e => e.getAttribute('aria-controls') || e.getAttribute('aria-owns') || ''")
            if ref:
                scope = self._page.locator(f'[id="{ref}"]')
        opts = (scope.locator("[role=option]") if scope is not None
                else self._page.locator("[role=listbox] [role=option], [role=option], .dropdown-results > div"))
        return [opts.nth(i) for i in range(min(opts.count(), 300)) if opts.nth(i).is_visible()]

    def combobox_options(self, key: str) -> list[str]:
        """Open a combobox and read its options (closed again with Escape). Long lists (countries,
        cities) are not read: those are answered by typing and picking the match."""
        try:
            self._open_options(key)
            texts = [" ".join(o.inner_text().split()) for o in self._visible_options(key)]
            self._page.keyboard.press("Escape")
            self._pause(0.2, 0.5)
        except Exception:
            return []
        return texts if 0 < len(texts) <= 40 else []

    def choose(self, key: str, option: str, kind: str) -> None:
        if kind == "combobox":
            want = option.strip().lower()
            # A search box (cities) may know only the first part: "Almaty, Kazakhstan" -> "Almaty".
            # Lists name things differently ("Kazakhstan" is "Kazakh" in a nationality list): a shorter
            # query last, the first 4 letters, and the pick below matches by shared start.
            # ... and a country-only list may know just the last part ("Kazakhstan", Ashby, 2026-12-06)
            queries = [option[:40]] + ([option.split(",")[0].strip(), option.split(",")[-1].strip()]
                                       if "," in option else [])
            if len(option.strip()) > 5:
                queries.append(option.strip()[:4])
            queries = list(dict.fromkeys(queries))
            opts, texts, pick = [], [], None
            for query in queries:
                loc = self._open_options(key)
                loc.fill("")
                loc.press_sequentially(query, delay=self.rng.randint(50, 90))   # type to filter
                for _ in range(4):                   # remote search lists arrive late
                    self._page.wait_for_timeout(700)
                    opts = self._visible_options(key)
                    if opts:
                        break
                texts = [" ".join(o.inner_text().split()).lower() for o in opts]
                pick = next((i for i, t in enumerate(texts) if t == want), None)
                if pick is None:
                    pick = next((i for i, t in enumerate(texts) if t.startswith(want) or want.startswith(t)), None)
                if pick is None:
                    words = [w for w in want.replace(",", " ").split() if len(w) > 2]
                    pick = next((i for i, t in enumerate(texts) if words and all(w in t for w in words)), None)
                if pick is not None:
                    break
            if pick is None and _NONE_ANSWER.match(option.strip()):
                # "N/A" against a long list whose own wording is "Did not take/Do not recall" (GRE Score,
                # SpaceX, 5 failed on 2026-12-06): the list's entry that means the same.
                for query in ("Did not", "Not applicable", "N/A", "None", "Prefer not", "Not "):
                    loc = self._open_options(key)
                    loc.fill("")
                    loc.press_sequentially(query, delay=self.rng.randint(50, 90))
                    self._page.wait_for_timeout(900)
                    opts = self._visible_options(key)
                    texts = [" ".join(o.inner_text().split()).lower() for o in opts]
                    pick = next((i for i, t in enumerate(texts) if _NONE_OPTION.search(t)), None)
                    if pick is not None:
                        break
            if pick is None and re.search(r"school|university|college|institution|degree", key + option, re.I):
                # A school missing from a fixed list (Greenhouse, 6 failed on 2026-12-05): its "Other"
                # entry is the true answer.
                loc = self._open_options(key)
                loc.fill("")
                loc.press_sequentially("Other", delay=self.rng.randint(50, 90))
                self._page.wait_for_timeout(1200)
                opts = self._visible_options(key)
                texts = [" ".join(o.inner_text().split()).lower() for o in opts]
                pick = next((i for i, t in enumerate(texts) if t in ("other", "other - not listed", "not listed")
                             or t.startswith("other ")), None)
            if pick is None:
                self._page.keyboard.press("Escape")
                raise LookupError(f"no option {option!r} in the list (saw: {texts[:5]})")
            self._approach(opts[pick])
            opts[pick].click()
            self._pause()
            return
        if kind == "checkboxes":                     # several answers, "; "-separated
            for part in [x.strip() for x in option.split(";") if x.strip()]:
                box = self._page.locator(f'{key}[value="{part}"]')
                if box.count() == 0:                 # match the label inside this question only
                    group = self._page.locator(key)
                    idx = next((i for i in range(group.count()) if " ".join(group.nth(i).evaluate(
                        "e => (e.labels && e.labels[0] ? e.labels[0].innerText : e.closest('label')?.innerText || '')"
                    ).split()).lower() == part.lower()), None)
                    if idx is None:
                        raise LookupError(f"no checkbox {part!r}")
                    box = group.nth(idx)
                self._approach(box.first)
                self._choose_input(box.first)
                self._pause(0.3, 0.9)
            return
        if kind == "buttons":                        # Ashby yes/no: the button inside the question
            btn = self._page.locator(key).first.get_by_role("button", name=option, exact=True).first
            self._approach(btn)
            btn.click(delay=self.rng.randint(40, 140))
            self._pause()
            return
        if kind == "select":
            loc = self._page.locator(key).first
            if not loc.is_visible():
                return          # a hidden list (Lever's US-only EEO block)
            self._approach(loc)
            loc.select_option(label=option)
        elif kind == "radio":
            loc = self._page.locator(f'{key}[value="{option}"]')
            if loc.count() == 0:                     # value differs from the text: match the label
                group = self._page.locator(key)
                idx = next((i for i in range(group.count()) if " ".join(group.nth(i).evaluate(
                    "e => (e.labels && e.labels[0] ? e.labels[0].innerText : e.closest('label')?.innerText || '')"
                ).split()).lower() == option.strip().lower()), None)
                if idx is None:
                    raise LookupError(f"no radio option {option!r}")
                loc = group.nth(idx)
            loc = loc.first
            self._approach(loc)
            self._choose_input(loc)
        else:
            # Ashby's consent box is a hidden <input> under a drawn square: check() needs force there
            # (seen live on a Snowflake form, 2026-12-05).
            loc = self._page.locator(key).first
            self._approach(loc)
            self._tick(loc, not is_negative(option))   # "Yes", "I agree", "I've read it": not a no
        self._pause()

    def _choose_input(self, loc) -> None:
        """Select a radio or tick a checkbox. Custom-drawn ones (Recruitee, Radix) hide the <input> with
        display:none, and even a forced check() cannot click what has no box («Element is not visible»; 18
        failed fills in the worker log, last on 2026-12-12). The label that draws it is clicked instead, and
        the state is read back: a click that changed nothing is a failure, not a filled form."""
        try:
            loc.check(force=not loc.is_visible(), timeout=5000)
            return
        except Exception as first:
            label = self._label_of(loc)
            if label is None:
                raise
            label.click(timeout=10000)
            if not loc.is_checked():
                raise first

    def _label_of(self, loc):
        """The label that draws a custom checkbox or radio, or None: an ancestor of the input, or the one that points
        at it with `for` (Recruitee puts it next to the input, not around it)."""
        label = loc.locator("xpath=ancestor::label[1]")
        if label.count() == 0 and (ident := loc.get_attribute("id", timeout=3000)):
            label = self._page.locator(f'label[for="{ident}"]')
        return label.first if label.count() else None

    def _tick(self, loc, on: bool) -> None:
        """Check or uncheck a box. Ashby's Radix box is a hidden <input> next to a <button role=checkbox> that holds
        the state: check() waited 30 s for a state that never came (2026-12-06), so the button is clicked. Recruitee's
        is an <input> one pixel wide under a <label for=...> that covers it: check() is refused («<label> intercepts
        pointer events») and the fallback then waited 30 s for a label around the input (4 failed fills on 2026-12-13,
        each shown to the owner as a Playwright trace). The label is clicked, at its edge so that a link inside it is
        not hit, and the state is read back; nothing here waits for an element that is not there."""
        try:
            (loc.check if on else loc.uncheck)(force=not loc.is_visible(), timeout=5000)
            return
        except Exception as first:
            refused = first
        button = loc.locator("xpath=preceding-sibling::button[@role='checkbox'][1] | "
                             "following-sibling::button[@role='checkbox'][1] | "
                             "ancestor::*[.//button[@role='checkbox']][1]//button[@role='checkbox']").first
        if button.count():
            if (button.get_attribute("aria-checked") == "true") != on:
                button.click(timeout=10000)
            return
        label = self._label_of(loc)
        if label is not None and loc.is_checked() != on:
            label.click(position={"x": 4, "y": 4}, timeout=10000)
        if loc.is_checked() != on:                   # nothing draws it: press the input itself
            with contextlib.suppress(Exception):
                (loc.check if on else loc.uncheck)(force=True, timeout=3000)
        if loc.is_checked() != on:
            raise refused

    def upload(self, key: str, path: str) -> None:
        self._page.locator(key).first.set_input_files(path)
        self._pause(1.0, 2.5)

    def click(self, selector: str) -> None:
        loc = self._visible_first(selector)
        self._approach(loc)
        loc.click(delay=self.rng.randint(40, 140))   # press and release, not an instant click

    def _visible_first(self, selector: str):
        """The first match that is on screen. A selector list also matches hidden helpers (Lever's
        `<button type=submit class=hidden id=hcaptchaSubmitBtn>` comes first in the page): `.first` clicked that
        one and waited 30 s for it to appear (67 of 76 click timeouts in the worker log, 2026-12)."""
        loc = self._page.locator(selector)
        with contextlib.suppress(Exception):
            for i in range(min(loc.count(), 10)):
                if loc.nth(i).is_visible():
                    return loc.nth(i)
        return loc.first                                # none on screen yet: wait for it, as before

    def invalid_fields(self, button: str) -> list[tuple[str, bool]]:
        """What would make the browser itself refuse to send the form of this button: (label, is it just empty).
        Nothing when the browser does not check: `novalidate`, or a button that is not the form's submit button."""
        try:
            found = self._visible_first(button).evaluate(_INVALID_FIELDS_JS, timeout=5000)
        except Exception:
            return []                          # cannot tell: the click and its outcome decide, as before
        return [(name, bool(empty)) for name, empty in found]

    def watch_validation(self) -> None:
        """Note, from the next click on, the fields the browser stops the form at (`stopped_by_validation`)."""
        with contextlib.suppress(Exception):
            self._page.evaluate(_WATCH_VALIDATION_JS)

    def stopped_by_validation(self) -> list[str]:
        """The fields the browser refused the click for. Only a certain answer: they were reported invalid within the
        click itself and the form's submit event never came. A form that was sent and then cleared has invalid
        fields too, and a page that moved on has no notes left: both give nothing."""
        try:
            w = self._page.evaluate("() => window.__jpValidation || null")
        except Exception:
            return []
        return list(w["fields"]) if w and not w["submitted"] else []

    def empty_required(self, fields: list) -> list[str]:
        """Labels of required fields that are still empty in the live page: text has no value, a file
        input no file, a combobox no chosen value, buttons none pressed, a radio group none checked."""
        missing = []
        for f in fields:
            if not getattr(f, "required", False):
                continue
            try:
                loc = self._page.locator(f.key)
                if loc.count() == 0:
                    missing.append(f.label)
                    continue
                el = loc.first
                if f.kind == "file":
                    filled = el.evaluate("e => e.files && e.files.length > 0")
                elif f.kind == "buttons":
                    filled = el.locator("button[aria-pressed=true]").count() > 0
                elif f.kind in ("radio", "checkbox", "checkboxes"):
                    filled = self._page.locator(f.key + ":checked").count() > 0
                elif f.kind == "combobox":
                    filled = el.evaluate("""e => {
                        if (e.value && e.value.trim()) return true;
                        let n = e;
                        for (let i = 0; i < 5 && n; i++, n = n.parentElement) {
                            const v = n.querySelector(
                                '[class*="single-value"],[class*="singleValue"],[class*="multi-value"]');
                            if (v && v.textContent.trim()) return true;
                        }
                        return false; }""")
                else:
                    filled = bool((el.input_value() or "").strip())
            except Exception:
                filled = False
            if not filled:
                missing.append(f.label)
        return missing

    def code_boxes(self, code: str) -> None:
        """Type an e-mailed code: Greenhouse shows one input per character after the «Security code» label."""
        boxes = self._page.locator("input[maxlength='1']:visible")
        if boxes.count() >= len(code):
            for i, ch in enumerate(code):
                boxes.nth(i).fill(ch)
                self._page.wait_for_timeout(int(80 + 120 * self.rng.random()))
            return
        field = self._page.locator("input[name*='code' i]:visible, input[id*='code' i]:visible, "
                                   "input[autocomplete='one-time-code']:visible").first
        field.fill(code)

    def _challenge_frame(self) -> str | None:
        """The URL of the challenge frame a person has to solve on the screen, None when there is none."""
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
            if widget_solved(self._page):
                continue                             # token granted: the check passed, this is done
            return src
        return None

    def challenge_visible(self) -> bool:
        """A captcha a person has to solve is on the screen: a visible challenge frame (reCAPTCHA,
        hCaptcha, Turnstile) of real size. Invisible widgets and the reCAPTCHA badge do not count.
        An already-solved widget does not count either: the reCAPTCHA checkbox and hCaptcha frames
        stay visible after the token is granted, and counting them made the worker click the anchor
        (which unchecks it) until the whole window ran out."""
        return self._challenge_frame() is not None

    def challenge_kind(self) -> str | None:
        """Which captcha the challenge on the screen is (`captcha_kind` of its frame), None without one.
        The page's invisible widgets (Ashby's reCAPTCHA, Lever's hCaptcha) never decide it."""
        src = self._challenge_frame()
        return captcha_kind(src) if src is not None else None

    def exists(self, selector: str) -> bool:
        return self._page.locator(selector).count() > 0

    def count(self, selector: str) -> int:
        return self._page.locator(selector).count()

    def screenshot(self, path: str) -> None:
        self._page.screenshot(path=path, full_page=True)

    def wait(self, seconds: float) -> None:
        self._page.wait_for_timeout(int(seconds * 1000 * (0.8 + 0.5 * self.rng.random())))

    def close(self) -> None:
        self._ctx.close()
        self._pw.stop()


_FIELD_NAME_JS = """const nameOf = x => {
    const own = x.labels && x.labels[0], group = x.type === 'radio' && x.closest('fieldset');
    const text = (group && group.querySelector('legend') || own || {}).innerText
        || x.getAttribute('aria-label') || x.placeholder || x.name || x.id || x.type || 'a field';
    return text.trim().split('\\n')[0].replace(/\\s*[*✱]\\s*/g, ' ').trim().slice(0, 80);
};"""
# The rules a browser applies to a click on a submit button (HTML «interactively validate the constraints»).
_INVALID_FIELDS_JS = "b => {" + _FIELD_NAME_JS + """
    const f = b.form;
    if (!f || b.type !== 'submit' || b.formNoValidate || f.noValidate) return [];
    const found = new Map();
    for (const x of f.elements)
        if (x.willValidate && !x.validity.valid) found.set(nameOf(x), x.validity.valueMissing);
    return [...found];
}"""
_WATCH_VALIDATION_JS = "() => {" + _FIELD_NAME_JS + """
    const w = window.__jpValidation = {fields: [], submitted: false};
    let clicked = null;
    document.addEventListener('click', () => { clicked = clicked ?? performance.now(); }, true);
    document.addEventListener('submit', () => { w.submitted = true; }, true);
    document.addEventListener('invalid', e => {
        if (clicked === null || performance.now() - clicked > 200) return;    // a later check: not the click's
        const n = nameOf(e.target);
        if (!w.fields.includes(n)) w.fields.push(n);
    }, true);
}"""

# Visible widget checkboxes, one selector per provider (frame_locator + element inside the iframe).
_CHECKBOXES = [("iframe[src*='hcaptcha.com/captcha/v1']", "#checkbox"),
               ("iframe[src*='recaptcha/api2/anchor']", "#recaptcha-anchor")]

# The token lands in a (hidden) textarea on the main page once the check passes.
_TOKENS = ["#g-recaptcha-response", "[name='h-captcha-response']", "[name='cf-turnstile-response']"]


def widget_solved(pw) -> bool:
    """Whether a widget on the page already granted its token: a checked checkbox, or a non-empty
    response textarea. The frames stay visible after solving, so 'a frame exists' is not evidence
    of an unsolved challenge — and re-clicking a checked box unchecks it."""
    for sel in _TOKENS:
        try:
            for el in pw.locator(sel).all():
                if (el.input_value() or "").strip():
                    return True
        except Exception:
            pass
    for _frame_sel, box_sel in _CHECKBOXES:
        try:
            box = pw.frame_locator(_frame_sel).locator(box_sel)
            # A probe, not a wait: most pages lack one of the two checkbox frames (the challenge's own frame has
            # no checkbox at all), and Playwright waits the whole default timeout (30 s) for a missing element:
            # 60 s per call seen live (2026-12-12), in every poll of a captcha wait.
            if (box.get_attribute("aria-checked", timeout=300) or "") == "true":
                return True
        except Exception:
            pass
    return False


def is_negative(answer: str) -> bool:
    """A checkbox answer that means "no". Anything else ("Yes", "I agree", "I've read it 👍") ticks it:
    a consent answered in words used to leave the box empty and stop the submit."""
    return answer.strip().lower() in ("no", "false", "off", "нет", "0", "")


# --- one browser per profile, tasks in tabs (several at once) ----------------------------------------------


def _launch_args(mode: str) -> list[str]:
    args = [f"--window-position={OFFSCREEN[0]},{OFFSCREEN[1]}"] if mode == "offscreen" else []
    args.append("--disable-features=Translate,TranslateUI,msEdgeTranslate")   # no translate bubble
    args.append("--remote-debugging-port=0")      # localhost DevTools: the tasks attach here
    return args


def _devtools_url(profile_dir: Path) -> str | None:
    try:
        port = (profile_dir / "DevToolsActivePort").read_text(encoding="utf-8").splitlines()[0].strip()
        return f"http://127.0.0.1:{port}" if port else None
    except (OSError, IndexError):
        return None


def _window_bounds(ctx, page, bounds: dict) -> None:
    cdp = ctx.new_cdp_session(page)
    win = cdp.send("Browser.getWindowForTarget")["windowId"]
    cdp.send("Browser.setWindowBounds", {"windowId": win, "bounds": {"windowState": "normal"}})
    cdp.send("Browser.setWindowBounds", {"windowId": win, "bounds": bounds})


CLOSE_WAIT_S = 30          # how long a new browser waits for the old one on the same profile to exit


class BrowserHosts:
    """One live browser per profile, opened once and kept between tasks; every task attaches to it over CDP
    in its own tab, so several tasks run at once with the same profile and the same sign-ins. (Two
    processes cannot both launch one profile: that is what broke the worker on 2026-12-05.) A browser idle
    for `idle_close_s` is closed; the next task opens it again."""

    def __init__(self, profiles_dir: Path, mode: str = "offscreen", idle_close_s: float = 600):
        import threading

        self.profiles_dir, self.mode, self.idle_close_s = profiles_dir, mode, idle_close_s
        self.visible = False                 # /view in Telegram: the windows on the screen (owner watches)
        self._lock = threading.Lock()
        self._hosts: dict[str, dict] = {}
        self._closing: dict = {}             # profile -> the thread of a browser that is still exiting

    def acquire(self, name: str) -> tuple[str, Path]:
        """The DevTools URL of the browser for profile `name` (started if needed) and its profile dir."""
        import queue
        import threading
        import time

        self.close_idle()
        with self._lock:
            h = self._hosts.get(name)
            if h is None or not h["thread"].is_alive():
                old = self._closing.pop(name, None)
                if old is not None:
                    # The profile stays locked until the old browser has exited: launching at once died with
                    # «Failed to launch the browser process» (exit 21; hh raise looks, 2026-12-13).
                    old.join(timeout=CLOSE_WAIT_S)
                ready: queue.Queue = queue.Queue()
                stop = threading.Event()
                profile = self.profiles_dir / name
                t = threading.Thread(target=self._host, args=(profile, ready, stop), daemon=True,
                                     name=f"browser-{name}")
                t.start()
                got = ready.get(timeout=120)
                if isinstance(got, BaseException):
                    raise got
                h = {"thread": t, "stop": stop, "url": got, "profile": profile, "users": 0, "last": time.time()}
                self._hosts[name] = h
            h["users"] += 1
            h["last"] = time.time()
            return h["url"], h["profile"]

    def release(self, name: str) -> None:
        import time

        with self._lock:
            h = self._hosts.get(name)
            if h is not None:
                h["users"] = max(0, h["users"] - 1)
                h["last"] = time.time()

    def close_idle(self) -> None:
        import time

        with self._lock:
            for name, h in list(self._hosts.items()):
                if h["users"] == 0 and time.time() - h["last"] > self.idle_close_s:
                    h["stop"].set()
                    self._closing[name] = h["thread"]
                    del self._hosts[name]

    def close_all(self) -> None:
        with self._lock:
            for h in self._hosts.values():
                h["stop"].set()
            self._hosts.clear()

    def _host(self, profile: Path, ready, stop) -> None:
        """The thread that owns the browser: Playwright's sync objects live in the thread that made them."""
        from playwright.sync_api import sync_playwright

        pw = None
        try:
            pw = sync_playwright().start()
            profile.mkdir(parents=True, exist_ok=True)
            quiet_profile(profile)
            # A browser that was killed (the watchdog, a crash) leaves its port file behind: read before the new one
            # rewrote it, every tab got ECONNREFUSED on the dead port (2026-12-14, two hh raise looks).
            with contextlib.suppress(OSError):
                (profile / "DevToolsActivePort").unlink()
            ctx = pw.chromium.launch_persistent_context(
                str(profile), headless=self.mode == "headless",
                channel=os.environ.get("JOBPIPE_BROWSER_CHANNEL") or None,
                args=_launch_args(self.mode), viewport={"width": 1280, "height": 860}, no_viewport=False)
            url = None
            for _ in range(50):
                url = _devtools_url(profile)
                if url:
                    break
                stop.wait(0.2)
            if not url:
                raise RuntimeError("the browser gave no DevTools port")
            ready.put(url)
            # Keep this Playwright connection served: sync Playwright handles the browser's messages only
            # while it is called, and a new tab opened by a task waited for it forever (every task after
            # the host went idle timed out in goto, 2026-12-05). wait_for_timeout runs its event loop.
            keeper = ctx.pages[0] if ctx.pages else ctx.new_page()
            shown, calm_at = False, 0.0
            while not stop.is_set():
                if self.mode == "offscreen" and self.visible != shown:   # /view, /hide from Telegram
                    shown = self.visible
                    with contextlib.suppress(Exception):
                        _window_bounds(ctx, keeper, ONSCREEN if shown else {"left": OFFSCREEN[0],
                                                                             "top": OFFSCREEN[1]})
                keeper.wait_for_timeout(500)
                if self.mode == "offscreen" and time.monotonic() >= calm_at:
                    # every new tab asks Windows for the foreground, is refused, and the hidden window's taskbar
                    # button turns orange: never let that stay (see system.py)
                    calm_at = time.monotonic() + 2
                    with contextlib.suppress(Exception):
                        system.calm_taskbar()
            with contextlib.suppress(Exception):
                ctx.close()
        except BaseException as e:   # the caller is waiting on `ready`: never leave it hanging
            ready.put(e)
        finally:
            if pw is not None:
                with contextlib.suppress(Exception):
                    pw.stop()


class CdpPage(PlaywrightPage):
    """A task's own tab in the shared browser of its platform (BrowserHosts). Closing it closes the tab only."""

    def __init__(self, hosts: BrowserHosts, platform: str, timeout_ms: int = 30000,
                 rng: random.Random | None = None):
        from playwright.sync_api import sync_playwright

        self.mode = hosts.mode
        self.rng = rng or random.Random()
        self._hosts, self._name = hosts, platform
        url, self.profile_dir = hosts.acquire(platform)
        self._pw = sync_playwright().start()
        try:
            self._browser = self._pw.chromium.connect_over_cdp(url)
            self._ctx = self._browser.contexts[0]           # the persistent profile: its cookies and sign-ins
            self._page = self._ctx.new_page()
            self._page.set_default_timeout(timeout_ms)
        except BaseException:
            with contextlib.suppress(Exception):
                self._pw.stop()
            hosts.release(platform)
            raise

    def hide(self) -> None:
        if not self._hosts.visible:      # the owner asked to watch (/view): the window stays on the screen
            super().hide()

    def close(self) -> None:
        with contextlib.suppress(Exception):
            self._page.close()
        with contextlib.suppress(Exception):
            self._pw.stop()                                  # disconnects; the browser stays for the next task
        self._hosts.release(self._name)
