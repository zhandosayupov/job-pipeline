# 0055. Applying, tailoring, questions and mail in Rust, as libraries first

Date: 2026-12-23. Status: accepted for the code; no command or service uses it yet.

## Context
Stage 5 of the rewrite (ADR 0049) is the code that acts in the owner's name: applications, form answers, CVs, replies.
A mistake here costs more than anywhere else, and most of it is called by the bot and the worker API, which come next.

## Decision
- `services/apply.py`, `questions.py`, `tailor.py`, `live.py` are in `jobpipe-apply`; `inbox.py`, `reply.py` and the sending
  half of `email_apply.py` are in `jobpipe-mail`. No command reaches them in this change, so nothing can act.
- The rules stay where they were: an application goes out only through `decide_apply()`, every external action reserves its key
  in `side_effects` first, an unknown outcome is the owner's to settle and is never retried blindly, sensitive topics always ask.
- Equality with Python is tested on random walks, not only on single calls: a walk calls what the timers, the worker and the owner
  call, in and out of order, and compares every answer, message, prompt, draft and table (`tools/rust_golden_*.py`).
- Both versions may share `answers.yaml`. Rust puts quotes around text that a YAML 1.2 reader would take for a number (`1e3`).

## Differences from Python, on purpose
- A letter that fails the truth gate twice is not written to a file. Python writes it and then does not use it.
- Texts of system errors (SMTP, IMAP) name the Rust error. They are shown to the owner and compared by nothing.

## Consequences
- An answer like `1e3` that Python saved without quotes does not load in Rust, which stops with an error. Look for one in
  `kb/answers.yaml` before switching.
- `run apply`, `run tailor`, `run inbox` and the queue's mail tasks are wired together with the bot.
