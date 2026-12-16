# 0041. A raise stops at hh's captcha: only confirmed raises are counted, the owner is told once, raising waits

Date: 2026-12-13 · Status: accepted by the owner (asked why only two resumes were raised) · Amends ADR 0039 (the worker
is no longer unchanged) · Applies CLAUDE.md «No bypassing defences»

## Context
* The owner saw two resumes raised out of seven. The events said otherwise: `hh / resumes / raised` 3 at 12:40, 1 at
  13:00, 1 at 13:31.
* The history of the worker's own `hh` browser profile shows what happened. At 12:40:24, 13:00:53 and 13:31:35, seconds
  after the click, the tab went to `almaty.hh.kz/account/captcha?state=…`, titled «Подтвердите, что вы не робот». hh's
  front end does that when the raise request is answered with a redirect (its code navigates to the URL of a 302).
* The loop knew nothing of it: it looked for the next button, found none on the check page, took that for the end of
  the list and counted the click that had met the check as a raise. The resumes' own «updated» times, which the page
  carries as data, agree: two raised by the worker at 12:40:11 and 12:40:18, none at 13:00 and 13:31, five raised by the
  owner by hand at 13:40:13–17.
* CLAUDE.md: a captcha stops the platform and the owner is told; nothing is bypassed. Neither happened for a raise.

## Decision
* After each click the worker gives hh up to 10 s to answer. A raise is counted only when the resume's button has
  turned into a time (one button fewer). The tab left the resume pages: `/account/login` is a sign-in, anything else is
  the check. A challenge frame over the same page is the check. Nothing of that after 10 s: «hh did not react». The
  look stops at the first click that was not a raise: no second click, nothing is solved or bypassed. A page load that
  already is the check stops it before any click.
* The result carries `captcha: true` for a check. The VM records the event (`raised` as confirmed, the error), holds
  raising for 4 hours (control flag `hh.raise.hold_until`; `queue_raise` waits) and tells the owner once per episode:
  what happened, how many were raised before it, that nothing is bypassed, and that the resumes can be raised by hand
  or by hh's own bot. A look that raises something again ends the episode, so the next check is news again.
* A sign-in after a click and «did not react» are errors in the event only: no hold, no message.

## Consequences
* While hh challenges the worker's session the resumes are raised by the owner (hh.kz → «Мои резюме») or by hh's own
  bot (offered after a manual raise: «Пусть поднимает бот»; the owner's choice, nothing is set up here). The worker
  tries again once per 4 hours instead of every half hour, so hh is challenged at most once per 4 hours.
* `raised` in the event is what hh confirmed, not the number of clicks.
* A page-source search for «captcha» is not a check: hh's ordinary resume list carries the word in its scripts (the
  real-Edge run of this change found it), so the same-page case looks for a challenge frame.

## Left out
* Waiting for the owner to pass the check in the worker's window, as applications do (ADR 0031, 0036): a window
  coming up every few hours for something that takes a minute by hand.
* Telling when hh stops challenging: the first look after the hold finds out by itself.
