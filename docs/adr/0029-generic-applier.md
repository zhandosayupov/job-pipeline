# 0029. Every site is applied to through the browser (generic applier)

Date: 2026-12-01 · Status: accepted · Extends ADR 0006 and ADR 0016

## Context
Jobs from boards (We Work Remotely, Arbeitnow, LinkedIn alerts, Telegram, careers pages) got an
"apply manually" note. The owner logs in to the sites in the worker's browser and wants every
application to go through the browser automatically.

## Decision
* `platform_of()` returns `generic` for any host that is not a known ATS. A lookalike domain is
  never trusted as an ATS; it is just a site.
* `generic` is in `apply_platforms` by default and has its own daily cap (`generic: 10`).
* The `generic` applier opens the job page in `profiles/generic`, where the owner logs in to the
  sites once.
  * If the page has no form, it follows the page's "Apply" link, at most twice, preferring a link
    to another site. mailto and javascript links are never followed.
  * On Lever it appends `/apply` and on Ashby `/application`. Then it scans, fills and submits
    like every applier.
* Every rule of ADR 0016 applies unchanged: dry run per platform (on by default), caps, the truth
  gate, sensitive answers and pause. A captcha or a missing form stops the application with a
  screenshot; nothing is bypassed.
* A form the generic applier cannot read becomes a failed fill, which the owner sees.
