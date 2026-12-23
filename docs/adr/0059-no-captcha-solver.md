# 0059. The worker never works on a captcha

Date: 2026-12-24 · Status: accepted (the owner, 2026-12-24) · Supersedes ADR 0031 (the captcha part)

## Context
ADR 0031 let the worker click a captcha's checkbox and, with an optional package, solve image tasks with a model.
`CLAUDE.md` says "no captcha solvers", so the rule and the code disagreed. The optional package was also the only thing that
brought Pillow into the lock file, with an open advisory that has no fixed version.

## Decision
- The solver is removed: the checkbox click, the image agent, the `solver` dependency group, `--solver` and `JOBPIPE_SOLVER`.
- A visible captcha brings the Edge window on the screen and the owner passes it there, as in ADR 0012 and ADR 0036. With
  nobody at the laptop, or under `/mute`, the application goes back for a later try.
- `page.py: widget_solved` stays. It only reads whether the owner has passed the check.
- The other part of ADR 0031, the e-mailed security code, is unchanged.

## Consequences
Checks that used to pass at the checkbox now wait for the owner, so more applications wait.
