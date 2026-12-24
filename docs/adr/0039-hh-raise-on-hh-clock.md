# 0039. The hh resume raise looks every half hour, on hh's own clock

Date: 2026-12-13 · Status: accepted by the owner (asked why the resume is not raised on time) · Extends ADR 0026
(the worker reads hh in its logged-in browser)

## Context
* hh lets each resume be raised in search once in four hours, counted from **that resume's own** last raise; a raised
  resume's button turns into «Поднять в HH:MM». The owner has several resumes, raised at different moments.
* The `hh.raise` task was queued once per 4-hour UTC window (00, 04, 08, …) and only when `collect` reached the hh
  source (a run every second hour that can take 80 minutes). The worker clicks every free button and reports how many
  it raised.
* The events of 2026-12-12 show the flaw (`hh / resumes / raised`): 00:40 raised 7, 04:21 raised **0**, 08:52 raised 7,
  12:31 raised **0**. An attempt a few minutes before hh freed the resumes found nothing, and its window was used up,
  so the next attempt came in the next window: 8 h 12 min between two real raises, twice what hh allows. On
  2026-12-13 the 04:04 collect was killed by its timeout and the raise of that window came at 06:21; the raise of
  08:12 was only 1 h 49 min after the previous one. The owner saw a resume that was not raised on time.

## Decision
* `collect.queue_raise()` is called by `run apply` (every 15 minutes, next to `requeue_failed` and `schedule`), and no
  longer by `collect`. It queues one `hh.raise` task when the hh source is enabled and `raise_resumes` is not off,
  the kill switch is off, no `hh.raise` task is pending or running, and the newest one was created at least 25 minutes
  ago: every other tick, about every half hour. A resume is raised within half an hour of hh freeing it.
* Each attempt is an external action: its key (`hh.raise:<YYYY-MM-DDTHH:MM>`) is reserved in `side_effects` before the
  task exists, as before. A look that finds nothing free is a done attempt.
* A look that found nothing free (`raised: 0`, no error) is no longer recorded as an event (it would be 48 a day); a
  raise (`raised > 0`) and an error still are.
* One attempt waits for the worker at a time, so a laptop that sleeps does not collect a queue of attempts.
* The worker is unchanged: `raise_resumes` still clicks `[data-qa=resume-update-button]` while one exists.

## Consequences
* A raise is at most about half an hour late. The owner's logged-in `hh` profile loads «My resumes» up to 48 times a
  day instead of 6, each a plain page load plus the clicks hh offers.
* If hh removes the button, every look reports «raised 0» and nothing says so (as before); the resume simply stops
  being raised.

## Left out
* Reading «Поднять в HH:MM» to schedule the next attempt to the minute. It would save page loads, but it needs a parser
  of a text that hh may change; the half-hour look needs none.
