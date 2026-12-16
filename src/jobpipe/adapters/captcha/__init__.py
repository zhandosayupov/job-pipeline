"""Free, local captcha attempts (ADR 0031, supersedes the "owner only" rule of ADR 0012).

Two layers, cheapest first:

1. `ChallengerSolver.solve()` clicks the widget checkbox in the challenge iframe (hCaptcha,
   reCAPTCHA v2) with plain Playwright. Many checks pass at the checkbox on a real, logged-in
   browser profile; no model, no key, no network beyond the site itself.
2. If the challenge escalates to an image grid and `hcaptcha-challenger` is installed with a
   `GEMINI_API_KEY` (Google AI Studio free tier), its async agent attaches over the browser's
   localhost DevTools endpoint and solves the visual task. Nothing is bought or outsourced.

Both layers work only on the challenge a site put in the owner's own browser session: no proxies,
no fingerprint changes, no third-party token services. Whatever the layers cannot solve stays with
the owner: the worker shows the Edge window, as before.
"""
from __future__ import annotations

import logging
import time

log = logging.getLogger("jobpipe.captcha")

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


class ChallengerSolver:
    """The port's only adapter. `solve()` is best-effort and never raises: any failure means
    False, and the worker's owner fallback takes over."""

    def __init__(self, page, wait_s: float = 6.0):
        self.page = page
        self.wait_s = wait_s

    def solve(self) -> bool:
        pw = None
        getter = getattr(self.page, "playwright_page", None)
        if getter:
            pw = getter()
        if pw is None:                       # a fake page in tests / a headless scan: nothing to click
            return False
        if widget_solved(pw):                # already passed: clicking again would uncheck it
            return True
        clicked = self._click_checkbox(pw)
        if not clicked:
            return self._agent_solve(pw)
        time.sleep(self.wait_s)              # the widget token needs a moment, an image task may open
        if widget_solved(pw):                # the checkbox check passed
            return True
        # An image grid may have opened: the agent layer takes it. One more click would only reset
        # the checkbox, so the checkbox layer is done either way.
        return self._agent_solve(pw)

    def _click_checkbox(self, pw) -> bool:
        for frame_sel, box_sel in _CHECKBOXES:
            try:
                box = pw.frame_locator(frame_sel).locator(box_sel)
                if box.count() == 0 or not box.is_visible():
                    continue
                box.click(timeout=5000)
                log.info("captcha: clicked %s in %s", box_sel, frame_sel)
                return True
            except Exception as e:
                log.debug("captcha: %s not clickable: %s", frame_sel, type(e).__name__)
                continue
        return False

    def _agent_solve(self, pw) -> bool:
        """The image-challenge layer: hcaptcha-challenger's agent over CDP. Optional on purpose —
        it pulls onnxruntime/opencv and wants GEMINI_API_KEY (free tier)."""
        if self.page.__class__.__name__ != "PlaywrightPage":
            return False
        try:
            from hcaptcha_challenger.agent import AgentConfig, AgentV  # noqa: F401  (optional dep)
        except Exception:
            return False
        url = self.page.cdp_url()
        if not url:
            return False
        return _run_agent(url, pw.url)


def _run_agent(cdp_url: str, page_url: str) -> bool:
    """Run the async agent in its own loop against the same browser; returns whether it cleared it."""
    import asyncio

    async def _go() -> bool:
        from hcaptcha_challenger.agent import AgentConfig, AgentV
        from playwright.async_api import async_playwright

        async with async_playwright() as p:
            browser = await p.chromium.connect_over_cdp(cdp_url)
            context = browser.contexts[0]
            page = next((pg for pg in context.pages if pg.url == page_url), context.pages[0])
            agent = AgentV(page=page, agent_config=AgentConfig())
            await agent.robotic_arm.click_checkbox()
            await agent.wait_for_challenge()
            return bool(agent.cr_list)

    try:
        return asyncio.run(_go())
    except Exception as e:
        log.info("captcha: agent could not solve it: %s: %s", type(e).__name__, str(e)[:120])
        return False
