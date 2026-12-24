"""Plain words for what went wrong in the browser: the owner reads these in Telegram.

Playwright appends a «Call log:» with a line per retry to every error, and a closed or lost browser used to reach the
owner as such a trace, once per application (2026-12-13: 16 of them in half an hour, while the laptop went in and out
of standby). One line is enough, and a lost browser is not the application's fault.
"""
from __future__ import annotations

import re

# The browser went away under the task: connected standby cuts Edge's debugging socket, the window was closed, or
# the process crashed. Not matched on purpose: "Execution context was destroyed" (an ordinary navigation).
_LOST = re.compile(r"Target page, context or browser has been closed|Target closed|Browser has been closed|"
                   r"Connection closed|browser has disconnected|Page crashed|Target crashed|ws disconnected", re.I)

BROWSER_LOST = "the browser closed during the task (laptop standby or a closed window)"


def browser_lost(e: BaseException) -> bool:
    return type(e).__name__ == "TargetClosedError" or bool(_LOST.search(str(e)[:2000]))


def plain_error(e: BaseException, limit: int = 200) -> str:
    """The exception on one line, without Playwright's call log."""
    if browser_lost(e):
        return BROWSER_LOST
    line = " ".join(str(e).split("Call log:", 1)[0].split())
    return f"{type(e).__name__}: {line}"[:limit] if line else type(e).__name__
