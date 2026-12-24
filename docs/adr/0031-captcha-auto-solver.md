# 0031. Captchas: local solver first, the owner as fallback

Date: 2026-12-02 · Status: superseded by ADR 0059 (the solver is removed; the e-mailed code stays) · Supersedes ADR 0012 (captcha part only)

## Context
ADR 0012 stopped every captcha for the owner. In practice the worker is a real, logged-in Edge
window, and most challenges are a checkbox on an hCaptcha / reCAPTCHA v2 widget or an image task.
Waiting for the owner each time stalled applications for 30 minutes at a time. The project has no
budget for a solving service.

## Decision
In the browser worker a visible challenge is first tried automatically, in the owner's own browser
session, with free local means only:
1. click the widget's checkbox (plain Playwright);
2. for an image task, `hcaptcha-challenger` (open source, a multimodal model via the owner's own
   `GEMINI_API_KEY`, free tier) attached over the browser's localhost DevTools endpoint.

If the challenge is still there, the window comes on screen for the owner exactly as before, and
after `captcha_wait_s` the task is deferred as before. `--solver none` (or `JOBPIPE_SOLVER=none` in
worker.env) switches the attempts off.

Unchanged from ADR 0012: no third-party solving services, no proxies, no browser fingerprint
changes, no stealth patches, human-scale volume, and nothing is bypassed on the collection side
(HTTP, 403/429, robots). A Cloudflare "Just a moment" page is still for the owner.

## Consequences
* The solver is an optional dependency group (`uv sync --group solver`); without it only the
  checkbox click is tried.
* A solved challenge can be wrong: the site then shows it again, the loop notices and the owner
  is called. Nothing is submitted behind a challenge.
