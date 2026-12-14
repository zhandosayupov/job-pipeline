# 0045. The hh resume raise looks when a resume comes free, and standby no longer restarts the worker

Date: 2026-12-15 · Status: accepted (the owner reported that the resume is not raised) · Extends ADR 0039

## Context
On 2026-12-14 the laptop was in standby 13:04-15:36 and 16:51-19:18 UTC, where nothing can be raised. Awake, three
more things delayed a raise: the watchdog counted the standby as a frozen loop and killed the worker on waking; the
restarted worker read the dead browser's `DevToolsActivePort` and failed with ECONNREFUSED; and a look ten minutes
before hh freed the resumes was followed by the next one half an hour later.

## Decision
* `queue_raise()` skips the 25-minute gap once when a recorded raise is four hours old and no look was queued since.
* The port file is deleted before a browser is launched.
* A watchdog tick that took more than 5 minutes means standby: the loops' last sign of life is reset.

## Consequences
An awake laptop raises within 15 minutes (the `apply` timer) of hh freeing a resume. A sleeping laptop still raises
nothing: that needs the owner (keep it awake, raise by hand, or hh's own bot).
