# Rewriting jobpipe in Rust: the plan

Why, and the rules both versions follow: [ADR 0049](adr/0049-rewrite-in-rust.md). Each stage is one pull request (or
a few), ends with equal results and measured numbers, and waits for the owner's go-ahead. Switching a stage on the VM
is a separate step with its own yes.

Order: memory saved for the amount of code. Memory is what the VM lacks: a resident process counts all day, a peak
counts because `collect` hits its limit every run. Lines are of the Python code; peaks are from the VM, 2026-12-22.

| stage | what | Python lines | memory now | state |
|---|---|---|---|---|
| 1 | Foundation (config, SQLite, events, pause and runs, HTTP, notifier, log) and `collect` for Greenhouse | ~1,700 | the known peak of `collect`, 450 MB | switched 2026-12-24 |
| 2 | The other sources, deep links, hh scan queueing; then `run collect` is all Rust | ~1,300 | the rest of `collect`: 150 MB on the laptop, not measured on the VM | switched 2026-12-24 ([ADR 0050](adr/0050-engine-per-source.md)) |
| 3 | Queue, LLM router, `label`; the small commands: `selfcheck`, `retention`, `digest`, `backup` | ~2,000 | 40-60 MB for seconds, 400 times a day; `backup` 410, `retention` 264 once a day | switched 2026-12-24 ([ADR 0051](adr/0051-commands-in-rust.md)) |
| 4 | The bot with the worker API, cards, questions, dashboard | ~4,000 | **207 MB all day** | switched 2026-12-24 ([ADR 0053](adr/0053-gates-before-anything-that-acts.md), [ADR 0056](adr/0056-the-bot-and-every-command-in-rust.md)) |
| 5 | `tailor`, `inbox`, `apply` with policy, truth gate, forms, mail | ~4,500 | 40 MB for seconds; the 263 MB peak is tectonic, which stays | switched 2026-12-24 (ADR 0053, [ADR 0055](adr/0055-applying-and-mail-in-rust.md), ADR 0056) |
| - | The laptop worker (browser, scans, tunnel) | ~3,100 | nothing on the VM | stays in Python (the owner, 2026-12-23) |

## On the VM
The e2-micro, 2026-12-23/24. Python: the median of a full day before the switch. Rust: the first runs after it, one to three
of each, so treat the last digit as noise. CPU is what systemd counted for the unit.

| | Python | Rust |
|---|---|---|
| the bot, memory about 15 minutes after a start | 201 MB | 13 MB |
| the bot after 26 hours | 272 MB and 70 MB in swap | not known yet |
| free memory (`available`) right before and after the bot's switch | 426 MB | 591 MB |
| `collect`, CPU a run | 55.9 s | 9.9 s |
| `apply` | 6.8 s | 2.4 s |
| `label`, nothing to do | 2.8 s | 0.4 s |
| `inbox`, nothing new | 2.6 s | 1.0 s |
| `queue`, when it starts | 2.3 s | 0.2 s |
| `selfcheck` | 1.5 s | 0.1 s |

* With the day's number of runs the timers go from about 2,950 s of CPU a day to roughly 700-1,000: about a third or less. An estimate, not
  a measured day.
* Not all of it is the language. The Python day was measured before PR 175 made its `collect` cheaper, and before the shortlist
  query was fixed in both versions (ADR 0057), which cost every command about 0.5 s.
* The bot's CPU hardly changed: about 0.5% of a core in both.
* `collect` holds 24-28 MB itself. Its unit still peaks at 315-343 MB, because systemd counts the cached database file, which
  the system takes back when it needs the memory.
* `backup`, `retention` and `digest` have not had a timed run of their own yet.

## Notes for each stage
* **2.** The same fetch, prefilter and dedupe with other parsers, so little new risk. Measure the peak of `collect` without
  Greenhouse on the VM before a switch: it says how much this stage can save. `ingest_postings` (job-alert mail) and `ingest_web_scan`
  (pages the worker read) use this code from Python processes; they stay in Python until stages 4 and 5.
* **3.** Before the bot because the bot needs the queue. The `backup` and `retention` peaks are page cache: on the laptop
  the Python processes hold about 50 MB. ADR 0040's `queue_due.py` check goes away: an empty Rust run costs what the check does.
* **4.** The largest steady saving, and the largest risk so far: it holds the pause switch and the approvals. It runs
  beside the Python one on a test bot token first. Only one process may poll a token, so the switch is a stop and a start.
  If the owner wants this memory sooner, replacing aiogram with plain Bot API calls in Python was estimated at about
  -140 MB in ADR 0040, but that work is thrown away later.
* **5.** The strictest rules live here: the truth gate, `decide_apply()`, at most one submit or send. Little memory to win.
  Port the gates with every Python test case as a shared table before anything that acts.
* **The worker stays in Python.** Playwright has no official Rust version, the laptop has the memory, and a mistake there
  sends a wrong application. The captcha solver is not ported either.

## What "done" means for a stage
1. Shared answers for the pure functions, and `compare.py` (or its like) equal on fixtures in CI and on real recorded data
   on the laptop.
2. Peak memory and CPU time of both versions, measured the same way, reported as they are.
3. Only after a switch and a quiet week: the Python code of that part is deleted.
