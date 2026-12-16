"""Captcha solving port (ADR 0031). The worker calls the port; a solver adapter drives the real
challenge. A solver may only work on the challenge a site put in the owner's own browser session:
no proxies, no fingerprint changes, no third-party token services."""
from __future__ import annotations

from typing import Protocol


class CaptchaSolver(Protocol):
    def solve(self, page) -> bool:
        """Try to solve the visible challenge on the live page. True = the challenge is gone (or was
        never there in the solver's view); False = could not solve it, the owner gets the window."""
        ...
