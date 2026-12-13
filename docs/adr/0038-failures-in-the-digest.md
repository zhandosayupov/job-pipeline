# 0038. Failed applications are a block in the morning digest, not a message each

Date: 2026-12-13 · Status: accepted by the owner (asked whether the failure messages should come as a digest: "Да,
сводкой") · Extends ADR 0028 (a quiet bot) and ADR 0037 (mute)

## Context
* On 2026-12-13 the worker reported 69 failed applications, and the bot sent 69 messages, most with a screenshot. They
  were a handful of causes repeated: the same sign-in wall (jobicy, 34 in three days), posts with no form (18), a
  captcha (19). The owner can do nothing about most of them when they arrive, and the daily requeue
  (`apply.requeue_failed`, from 06:00 local) already tries each application again, three tries in all, before it goes
  to `/pending`.
* What he can act on at once is a short list: a captcha he can pass in the window, a sign-in on a site, a refusal, a
  broken worker. Each of those already has its own limit of one message per site a day, except the captcha one.
* The sign-in wall of jobicy was not even recognised as one: `/my-profile` shows «Sign in or create an account to
  continue» with an e-mail field and no password, so `login_wall()` passed it and every attempt was a plain failure
  (26 in a day). It could never have been told once a day, because it was never told as a sign-in.

## Decision
* A failed fill or submit sends **no message**: `⚠️ Не удалось заполнить форму`, `⚠️ Не отправлено` and
  `📝 Подай вручную` are gone. The `apply_failed` event with its `error` text is the record, as before.
* A captcha that stopped an application is told **once per site per 24 hours** (control flag `captcha.noted.<site>`,
  the site being the platform's name or, for the generic applier, the host), with the line that the others of the
  kind come in the digest. The other immediate notices keep their own limits and are not changed: `🔑` a sign-in
  (`login.noted.<host>`, a day), `⛔` a refusal (`blocked.noted.<host>`, a day), `🛠` a broken worker (6 hours).
  Things that are not failures stay immediate: `❓` an unknown outcome of a click, approval cards, questions.
* The **digest** (`run digest`, 09:00) carries a block built by `services/failures.py`: the applications that failed
  since the previous summary, each by its latest failure, grouped by cause, with a count per site, one example and
  what became of the group since (sent on a retry, will be retried, waits in `/pending`, withdrawn). Pages with no
  form list their links (the last eight, the rest counted), since those are for the owner's hands: the old
  «📝 Подай вручную» message was the only place he saw them before the third try. Causes are a table of patterns over the
  texts the worker reports; a text no pattern knows is shown as «прочее» with its own words, so a new error is never
  hidden by the table.
* Only an `apply_failed` event with an `error` is a failure. The one the owner sets by hand (`actor = owner`) and the
  automatic second go at a click nobody confirmed (`{"retry": …}`, the application is `filling` again) are not.
* The summary covers `[failures.reported_at, now)`. The mark moves to the moment the summary **looked up to** only
  after Telegram took every message of the digest, so a muted digest (ADR 0037), a refused send, or a failure that
  happens while the digest is being built is in the next one. The first summary looks 24 hours back.
* `/failures` shows the same text on demand and does not move the mark.
* Worker: an apply link that leads to an account page asking for a sign-in is `LoginRequired`, not a failure
  (`sitecheck.sign_in_instead`: an account-like URL **and** sign-in words; the header's «Sign in» link alone is on
  every page). The VM then defers the application six hours, tries four times and tells the owner once a day.

## Consequences
* A bad day is one block in the morning. A screenshot of a failure is no longer sent; it stays in the application's
  artifacts folder.
* The owner learns of an ordinary failure up to a day later. What he can fix at once he still hears at once, once per
  site per day.
* The cause table follows the worker's texts and has to be kept in step with them: `tests/test_failures.py` lists
  the real texts of 2026-12-10..13.
* A site that fails the same way for every application shows as one line with a count, which is the signal to look at
  that site; nothing here pauses it.

## Left out
* Pausing a platform after N failures in a row, and moving links to Telegram posts straight to the manual list, were
  offered and not chosen; they stay with the owner's decision (`docs/TODO.md`).
