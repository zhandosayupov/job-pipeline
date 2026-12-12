# 0036. A captcha after the click: the owner passes it in the window

Date: 2026-12-12 · Status: accepted by the owner · Extends ADR 0012 and ADR 0031 (the owner-in-the-window part)

## Context
* Before the click a visible challenge brings the worker's window on screen and the task waits up to
  `captcha_wait_s` (5 minutes) for the owner (ADR 0012, 0031); the Telegram alert promises exactly that.
* After the click it did not. A challenge that the click itself brought up (Lever's hCaptcha, forms behind
  arbeitnow) was read by `Applier.submit()` as "the site refused it": the window stayed off the screen and the
  application failed at once with "nothing went out", with the owner at the laptop or not. The worker log of
  2026-12-12 holds 11 such results against 10 for the challenge before the click; Lever/Palantir failed 3 of 3.
* The kind of captcha was not recorded anywhere, so nobody could tell which platforms throw which.

## Decision
* After the click a challenge (`outcome() == "captcha"`) is treated like the one before it, with one difference:
  **the local solver is not used**. Only the owner touches the challenge.
  * Owner at the laptop (input within `OWNER_AWAY_S`, 5 minutes): the window comes on screen, the worker sends a
    heartbeat `captcha`, `captcha_kind` and the state "waiting for the owner to solve a captcha (<kind>, after
    the click)", and polls the outcome every 10 s for up to `captcha_wait_s`. The page sends the form by itself
    when the owner passes the check; the usual outcome check then confirms it, and the window goes away again.
  * The wait never runs past the task's lease (`TASK_BUDGET_S`, 540 s of the VM's 600 s): a late pass would be a
    "stale" result and the same job would be filled and sent again.
  * Owner away, not passed in time, or no lease left: as before, nothing went out and the application is
    `apply_failed` (the daily requeue, 3 tries, then the owner's list). The result now carries `captcha`.
* The kind is detected (`sitecheck.captcha_kind`): `hcaptcha`, `recaptcha` (Google), `turnstile`, `cloudflare` (the
  "Just a moment" page), `smartcaptcha`, `arkose`, `geetest`, `datadome`, `perimeterx`, `unknown`. The challenge
  frame on the screen is asked first (`PlaywrightPage.challenge_kind`), the page's markup and text second, so the
  invisible widgets Ashby and Lever load on every form do not name the challenge.
* The kind is kept in `Applier.captcha_kind`, sent in the heartbeat and in the fill and submit results, shown in
  the worker log (`captcha:hcaptcha`), named in the Telegram messages, and recorded in the data of the
  `applied` / `apply_failed` / deferral events (`captcha_kind`).

## Consequences
* Applications behind a post-click challenge can go out when the owner is at the laptop; at night they still
  fail at once, so a captcha never holds the single submit lane (submits run one at a time).
* The unattended path is unchanged: no solver, no relay, no bypass. Which platforms need the owner most is now a
  query over the events (`captcha_kind`), to decide where auto-apply is worth keeping.
* hh (`click_on_submit`) has its own submit flow and no challenge classification yet.
