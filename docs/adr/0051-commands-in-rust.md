# 0051. The unit's command says which version runs a timer job

Date: 2026-12-23 · Status: proposed (waits for the owner's review; nothing is switched) · Extends ADR 0049

## Context
Stage 3 of the rewrite brings `run queue`, `run label`, `run digest`, `run retention`, `backup` and `selfcheck` to Rust.
Collect needed a setting per source (ADR 0050), because both versions share one command. These commands are whole.

## Decision
* **No setting.** A timer job is switched by the `ExecStart` of its unit, one unit at a time, and switched back the
  same way. Both versions read the same config, write the same rows and leave the same `last_run.*` marks, so the
  self-check watches either.
* **`run queue` stays in Python until stage 5.** The Rust runner knows only the self-test tasks and `llm.ping`; it
  leases only the types it knows, so it cannot take and lose a task it does not. Inbox, question and e-mail tasks come
  with their stages.
* **Python owns the schema.** Rust refuses to write to a database of another version, except in `selfcheck`, which
  reports it.
* **Left out on purpose:** the pinned dashboard's refresh after a run (it comes with the bot, stage 4; until then a
  switched `label` or `digest` would leave the dashboard to the next Python command) and `backup --verify`.

## How it was compared
`rust/tools/compare_commands.py` seeds a database with jobs, applications, tasks and messages in every state, plays the
LLM providers and Telegram (good answers, broken ones, 429, 500, nonsense) and runs each command twice in both
versions. Every table, the output, the exit code and every request must be equal. The label checks, the hiding of
personal values and the wording of failures are also compared as shared answers (`tests/fixtures/rust_golden.json`).

## Measured
The laptop, WSL, 52,000 stored jobs, median of 3 (2026-12-23). The laptop was doing other work, so take the times as rough;
memory does not depend on that.

| | Python peak MB | Rust peak MB | Python CPU s | Rust CPU s |
|---|---|---|---|---|
| `run queue`, nothing to do | 51.1 | 9.8 | 0.47 | 0.03 |
| `run label`, one batch | 50.1 | 10.4 | 0.53 | 0.06 |
| `run digest` | 49.2 | 10.2 | 0.43 | 0.04 |
| `run retention`, everything old at once | 51.3 | 14.7 | 18.65 | 13.85 |
| `backup` | 47.0 | 12.9 | 1.02 | 0.48 |
| `selfcheck` | 58.8 | 9.8 | 1.11 | 0.11 |

* The gain is the start: an empty run costs almost nothing, so `ops/queue_due.py` (ADR 0040) can go when the queue moves.
* The 410 MB that systemd counts for `backup` on the VM is page cache, not the process. Rust will not change it much.
* Nothing was measured on the VM.
