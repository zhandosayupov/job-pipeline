# 0027. Auto-approve threshold for high-scoring jobs

Date: 2026-12-01 · Status: accepted · Extends ADR 0016

## Decision
* `policy.yaml: auto_approve_min_score` sets a label score (0-100). Below it the owner taps. The
  default is null (off); the owner chose 75.
* A job passes when every one of these holds:
  * it is shortlisted with a score at or above the threshold;
  * its company is not protected;
  * it is on a platform jobpipe applies on (`apply_platforms`).
* For such a job:
  * the tailor run creates its application as the owner's «В работу» button would, at most
    `auto_approve_per_run` per run because of the LLM quotas;
  * once its CV and letter pass the truth gate, they are approved as the owner's «Одобрить»
    button would.
* The same rule approves applications that are already `ready`, so it covers current and future jobs.
* Both actions are recorded as events with `actor: policy`.
* What stays as it was:
  * The submit is still decided only by `decide_apply()`: dry run per platform, daily caps, form
    answers, sensitive topics and pause.
  * Protected companies are never automatic.
  * A draft the truth gate blocks is never approved.
  * The approval card is still sent, so the owner can cancel.
