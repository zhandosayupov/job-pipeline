# 0028. A quiet bot: one decision per job, a todo queue, a pinned dashboard

Date: 2026-12-01 · Status: accepted · Extends ADR 0016 and ADR 0027; replaces the S2 instant cards

## Context
The owner could not keep up with the bot. Cards arrived in bursts, each button worked only once,
and a decision scrolled away before it was made.

## Decision
* **One decision per job.**
  * «В работу» (or a score at or above `auto_approve_min_score`) is the only approval a job needs.
  * The CV and letter are built and checked by the truth gate. The application then goes through
    `decide_apply()` like any other, with no second approval of the CV.
  * Approval cards remain for protected or manual drafts, for drafts the truth gate blocks, and
    for everything `decide_apply()` sends to the owner. That covers dry-run reports, unanswered
    form questions, sensitive topics and unknown submits.
* **A summary instead of cards.** A labeling run sends one message: how many jobs are new, how
  many go by themselves, and how many wait. It has a «Разобрать» button and is silent when nothing
  waits.
* **`/todo`: one message to tap through.**
  * What waits: protected jobs, plus shortlisted jobs from `label.todo_min_score` up to the
    auto-approve threshold. Best first.
  * Buttons on a job: «В работу», «Пропустить», «Protect», «Позже».
  * Each tap edits the same message into the next job and shows a «↩️ Вернуть» button for the
    last tap.
  * «Вернуть» undoes the tap while nothing has gone out. A skip goes back to `shortlisted` (a new
    job edge). An application is withdrawn while it is still `draft`, `tailoring` or `ready`;
    tapping «В работу» again starts a new attempt with its own key.
* **Results in place.** Buttons on older cards edit their own message with the result instead of
  sending a new one.
* **A pinned dashboard.**
  * One message, pinned and edited after every run and every tap. It shows what waits for the
    owner, the applications by stage, the worker and dry run.
  * The message is edited only when its content changed. It is recreated if the owner deletes it.
  * It replaces the "bot started" message.

## Consequences
* An application leaves without a look at its CV, as the owner asked. The truth gate, dry run
  per platform, daily caps and the sensitive-topic rules remain the guard.
