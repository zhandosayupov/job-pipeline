# 0049. jobpipe is rewritten in Rust, one part at a time, on the same database

Date: 2026-12-23 · Status: proposed (the owner decided to rewrite; this ADR and the first part wait for review) ·
Supersedes the "A rewrite in Rust" item under "Left out" in ADR 0040 · Extends ADR 0001, 0002, 0014

## Context
The owner asked to rewrite all of jobpipe in Rust, Go or C++, whichever is faster and lighter on memory. ADR 0040 had
put this off for cheaper fixes; those are done, and the VM (964 MB) is still short of memory, not CPU. Measured on
2026-12-22, the 24 hours before 21:38 UTC, from systemd's accounting (its peaks include page cache):

| unit | runs a day | CPU min a day | peak MB, median | peak MB, max |
|---|---|---|---|---|
| bot (resident) | - | - | 207 now | 212 |
| collect | 12 | 10.0 | 450.1 | 450.3, its `MemoryMax`: every run hits the limit |
| apply | 96 | 9.5 | 41.1 | 79.4 |
| queue | 242 | 9.0 | 38.6 | 81.8 |
| tailor | 157 | 7.8 | 38.9 | 263.2 |
| label | 144 | 6.5 | 61.9 | 97.8 |
| inbox | 61 | 2.7 | 41.0 | 67.1 |

## Decision
**Rust.** It has no runtime and no garbage collector, so memory is what the program holds. C++ would be as small, but
this program reads untrusted HTML, JSON and mail, and Rust rules out memory errors there. Go is simpler to write; its
garbage collector keeps spare heap, and a small resident process is the point here. We did not benchmark Go or C++.

**One part at a time, in `rust/`, next to Python.** Python stays in production, unchanged, until a part is switched.
The order and the reasons are in [plan-rust.md](../plan-rust.md). The owner approves each stage.

**Both versions share one SQLite file, by these rules:**
* Python owns the schema and is the only one that migrates. The Rust binary knows one schema version and refuses to
  start on any other. The tests build their database from Python's migration files.
* The same PRAGMAs, `BEGIN IMMEDIATE` and 30 s busy timeout. Reads, parsing and network calls happen outside write
  transactions; a write transaction covers at most one job, or the `last_seen` marks of one board.
* The same rows: state changes go through the same transition table and write the same event; a run writes the same
  `runs` row with pid and process start, so `/pause` stops a Rust process too; an external action reserves its key in
  `side_effects` first; the pause flag is checked at the same points.
* A part runs in one version at a time, and a heavy one stays under the same `heavy.lock`.

**A part is ported when both versions give equal results.** `tools/rust_golden.py` records Python's answers on made-up
texts, a Python test keeps the file current and the Rust tests must give the same. `rust/tools/compare.py` runs
both whole commands on the same boards and compares every table, the output and the messages to the owner. CI does both.

**Not ported:** the captcha solver. No new way around a refusal: 401, 403, 429 and robots.txt stop the source as before.

## Switching a part, and back
Nothing is switched by this ADR. For Greenhouse, after the owner's yes:
1. CI builds the binary (never the VM); it is copied to the VM. `jobpipe-rs check` reads the config and the schema
   version and writes nothing.
2. `greenhouse: {enabled: false}` in the VM's `sources.yaml` makes Python's `collect` skip it. A unit of its own
   (a second `ExecStart` would not run after a failed first one) starts `jobpipe-rs run collect --sources greenhouse`
   on the same schedule, under the same lock.
3. The self-check looks only at enabled sources, so **it must first learn that Rust runs this one**; otherwise a
   Greenhouse that stopped would go unnoticed.
4. Back: `enabled: true` and stop the new timer. The rows are the same, so there is no data to convert.

A release with a new migration must ship the matching Rust binary with it; until then the old one refuses to start.

## Measured
The first part: `collect` for Greenhouse. 82 real boards recorded on 2026-12-22 (191 MB of JSON, 15,221 jobs), served
from the same machine (laptop, WSL Ubuntu, Python 3.12.16) to the whole command. Peak is the process's `VmHWM`.
Usual run: 52,000 jobs stored, 1 listed job in 50 new, median of 3. First run: an empty database, measured once.

| | peak MB | CPU s | wall s |
|---|---|---|---|
| usual run, Python | 260.4 | 7.08 | 11.55 |
| usual run, Python with one query changed | 260.5 | 3.09 | 4.64 |
| usual run, Rust | 20.9 | 1.70 | 2.83 |
| first run, Python | 281.1 | 61.60 | 73.80 |
| first run, Rust | 57.6 | 20.92 | 32.02 |

Five tiny boards: Python 49.1 MB, Rust 15.1 MB. The Rust binary is 9.5 MB. Results were equal in all three rounds
(empty database, same boards again, changed boards with three failing), with the example filters and with open ones.

What these numbers do not say:
* **Most of the CPU gain is not Rust.** `_close_missing` finds a board's jobs with `substr(id, 1, n)`, which reads the
  whole table once per board. Rust uses a range of the primary key. The same one-line change in Python takes 7.08 s to
  3.09 s (second row). Against that, Rust is 1.8 times cheaper on a usual run. On a first run it is 2.9 times cheaper
  than Python as it is; the changed query was not measured there.
* **Much of the memory gain is the method.** Python holds a whole board (the largest is 42 MB of JSON); Rust reads it as
  a stream and skips the texts of known jobs. A streaming parser would lower Python's peak too, not below its 49 MB.
* **The VM will save less than the table shows.** The 450 MB there include page cache and all sources. The others stay
  in Python, and their own peak was not measured. The VM's numbers come after a switch.

## Consequences
* Until the end there are two versions of the ported code. CI fails when they disagree, so a change of a filter in
  Python also needs the change in Rust.
* Known differences, all on input that real boards did not contain: a lone surrogate in JSON, digits other than 0-9 in
  "N years", and a limit on regex backtracking (logged when hit). Rust does not refresh the pinned dashboard after
  a run; the queue does within five minutes.
* `run collect` without `--sources`, `--dry-run` and every source except Greenhouse are Python only. The Rust binary
  refuses them instead of doing part of the work.

## Check after a switch
The "Consumed" journal lines of both collect units (memory peak, CPU), `source_runs` for Greenhouse against the days
before (fetched, new, kept, closed), and `database is locked` in the journal.
