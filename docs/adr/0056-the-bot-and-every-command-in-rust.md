# 0056. The bot, the worker API and every command in Rust

Date: 2026-12-23 · Status: proposed (waits for the owner's review; nothing is switched) · Extends ADR 0049, 0051, 0053, 0055

## Context
Stages 4 and 5 were ported as libraries. This connects them: the resident bot with `/healthz` and the worker API, and the
commands `run apply`, `run tailor`, `run inbox` and the mail tasks of `run queue`.

## Decision
- **One process, as in Python.** `jobpipe-rs bot` polls Telegram, serves `/healthz` and the API of the laptop worker
  (ADR 0006) and refreshes the pinned dashboard. The laptop worker stays in Python; the routes and
  answers it sees are the same.
- **The unit's command switches it**, as in ADR 0051. Telegram lets one process poll a token, so the switch is a stop and a
  start, never both. The first run should be on the token of a test bot.
- **`run queue` can move too**: the runner now knows the mail, question and inbox tasks. It leases only types it knows.
- **`--replay` works for the bot** and only with an address on this machine, for the comparison below.

## Differences from Python, on purpose
- On stop, a running `getUpdates` is not waited for: the process ends and closes it. Restart by starting a new process.
- `--replay` and `check` exist only in Rust. Administrative commands (`effects resolve`, `backup --verify` and others)
  stay in Python.

## Fixed in both versions on the way
- One message without an id in `/worker/inbound` no longer leaves the messages before it stored without a triage task.
- A mail that cannot be read no longer hides the security code in the next one.
- Protecting a posting that names no company says so.

## How it was compared
- `rust/tools/compare_bot.py` starts both real processes on copies of one made-up database with a made-up Telegram on this
  machine, sends the same commands, taps and texts, calls the worker API and stops them with SIGTERM. Messages, buttons,
  answers and tables must be equal. The `control` and `events` tables are left out: they hold when the pin was redrawn.
- `compare_commands.py` covers `apply`, `tailor`, `inbox` and the mail tasks of the queue.
- Random walks through the bot and the worker API are shared answers (`tests/fixtures/rust_golden_{bot,worker_api}.json`).

## Measured
The laptop, WSL, a small made-up database, after the comparison's commands (2026-12-23), one run:

| | resident MB | own data MB |
|---|---|---|
| Python | 179.0 | 157.2 |
| Rust | 17.9 | 6.9 |

Not measured on the VM. Not tried against the real Telegram, Gmail, SMTP or an LLM, nor with the real laptop worker.
