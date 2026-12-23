# 0040. The VM starts only the work it has, one heavy job at a time, and the bot gets room

Date: 2026-12-13 · Status: accepted by the owner (asked what a rewrite in Rust would save, was shown the numbers below,
chose the cheap fixes first) · Extends ADR 0022 (timers); the tailor/collect rule of PR #81 becomes a lock

## Context
Measured on 2026-12-13 on the GCP e2-micro (2 shared vCPUs, 964 MB RAM, 2 GB swap), from systemd's per-run
accounting in the journal (24 h) and `vmstat`:
* CPU is not the bottleneck: 134 CPU-min a day (9% of one core), idle 85-89%. Memory is: 260 MB in swap, I/O wait
  8-10%, a load average of 4-8 that is processes waiting for the disk.
* `jobpipe run queue` started 1436 times a day (the timer is minutely): median 1.8 s of CPU and 35 MB each, 56 CPU-min
  a day, 42% of all the VM's CPU. In the same 24 h the VM queue finished **3 tasks** (`question.llm` 2, `inbox.reply` 1):
  every other task type is leased by the laptop worker through the API. Nearly all of an empty run is Python starting
  and importing the project (`import jobpipe.cli` alone is 37 MB). A bare standard-library check costs 0.04 s.
* Memory peaks: `collect` ~410 MB (the known Greenhouse JSON, `docs/TODO.md`), tectonic inside `tailor` and `inbox`
  up to ~250 MB, the resident bot ~200 MB. Only tailor-versus-collect was kept apart (PR #81, an `ExecCondition`);
  `collect` could start while `tailor` or `inbox` ran, and `backup` (03:00) starts together with the 03:00 `collect`
  every night.
* The bot's cgroup was capped at `MemoryMax=200M` while its working set is ~330 MB (201 MB resident, 129 MB in swap):
  976 limit hits and 53,139 anonymous refaults (~207 MB) in its first 28 minutes, and the API it serves to the laptop
  worker answered with ReadTimeouts. The same hour: a `collect` died of `database is locked` after 6.6 minutes,
  `selfcheck` once failed at `open_db`, and the laptop's tunnel hung.
* The resume raise (ADR 0039) now looks every half hour. A look that fails leaves an `unknown` side effect, and the
  queue runner tells the owner about every `unknown` one: four such messages had already gone out.

## Decision
* **The queue starts only when it has work.** `ops/queue_due.py`, standard library only, is the unit's
  `ExecCondition`. It exits 3 (nothing to do: systemd skips the unit, it is not a failure) unless a task of a type the
  VM handles is due, a lease has expired, an unknown outcome has not been told yet, or the last run is five minutes
  old. The five minutes keep the housekeeping that every run does (vanished runs, orphaned side effects, the
  `last_run.queue` mark the self-check reads, the dashboard refresh) and stay far below the self-check's 30 minutes.
  Any other exit code, a crash, a missing file or an unreadable database means "run", so a broken check never stops
  the queue. `tests/test_ops.py` fails when the task-type list in the check differs from `HANDLERS`.
* **One heavy job at a time.** `collect`, `tailor`, `inbox`, `backup` and `retention` run under one `flock`
  (`/var/lib/jobpipe/heavy.lock`). `tailor` (5 min) and `inbox` (15 min) skip a busy tick; `collect` waits up to 20
  minutes and `backup` and `retention` up to 25 (their `TimeoutStartSec` grew by the wait). The light jobs (`queue`,
  `apply`, `label`, `digest`, `selfcheck`) never take it: the apply tick carries the resume raise and must not sit
  behind an hour-long `collect`.
* **The bot gets `MemoryMax=400M`** (was 200M).
* **The queue runner no longer announces an unknown `hh_raise` outcome.** It costs nothing to repeat and comes again
  in half an hour; the self-check already skipped it.

## Consequences
* About 1,100 fewer Python starts a day on the VM: roughly 50 CPU-min a day and a 35 MB process less at the busiest
  moments. A task the VM handles still starts within a minute.
* `last_run.queue` is up to 5 minutes old instead of 1, and the pinned dashboard can be that late when nothing else
  refreshes it (`apply`, `label`, `collect` and the others refresh it after their runs).
* The journal gets one "Skipped due to 'exec-condition'" line per skipped minute.
* `tailor` and `inbox` idle while a `collect` runs, as `tailor` already did; with the heavy jobs in turn the peak is
  the bot plus one of them instead of several.
* The `flock` wrapper adds one tiny process to each heavy unit; stopping a unit signals the whole cgroup, as before.

## Left out
* Replacing aiogram with plain Bot API calls over httpx (~-140 MB: importing the bot module alone is 163 MB), the
  Greenhouse listing without `content=true` (~-300 MB in `collect`), a watchdog that restarts a hung ssh tunnel
  (`docs/TODO.md`).
* (Superseded by [ADR 0049](0049-rewrite-in-rust.md): the owner decided to rewrite.) A rewrite in Rust: it would cut CPU 5-8 times and memory by hundreds of MB, but costs months and risks the
  auto-apply, and the same memory is available from the items above.
* `MemoryHigh` or `MemoryLow` on the units: whether the kernel honours them here needs a run to see; measure first.

## Check after deploy
The "Consumed" journal lines of `jobpipe-queue` (runs and CPU a day), `memory.events` and `memory.swap.current` of
`jobpipe-bot`, the API's ReadTimeouts in the worker log, `vmstat`.
