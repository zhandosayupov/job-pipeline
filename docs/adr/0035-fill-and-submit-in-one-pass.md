# 0035. Fill and submit in one pass

Date: 2026-12-05 · Status: accepted by the owner · Amends the S4 fill/submit split

## Context
* Since S4 an application takes two worker tasks. `apply.fill` opens the form, fills it and reports;
  the VM runs `decide_apply()`; `apply.submit` opens the form again, fills it again and clicks.
* Measured on 2026-12-05: a submit took about 4 minutes, and the submit task waited in the queue for
  hours after the fill. 37 submits found a "changed" form on the second visit and went round again.

## Decision
* When a fill succeeds, the worker reports it with `inline: true` and keeps the page open.
* The VM handles the fill result as before. `decide_apply()` and every gate are unchanged. When the
  route is SUBMIT, `_start_submit()` reserves the side-effect key and queues the submit task. That task
  is leased at once to the same worker and returned in the answer to the fill result.
* The worker clicks in the page it filled: a random pause, the pause flag (`heartbeat`), the click,
  the outcome. It reports this as the submit task's result. An exception after the click is
  "clicked, unknown"; before the click, nothing went out. These are the same rules as the queued submit.
* Any other route is unchanged: an approval card, the question queue, dry run or defer. A submit that
  must wait (another one-at-a-time submit is running) stays in the queue. The queued submit, which
  opens and fills the form again, is still used for Approve from the owner and for queued submits.

## Consequences
* Each automatic application opens and fills the form once, and nothing waits in the queue between
  the fill and the click.
* The VM answers the fill result while the page is open. If the VM is slow, the page waits. Nothing is
  clicked without the VM's answer.
