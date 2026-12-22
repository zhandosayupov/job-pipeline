# 0050. `engine` in sources.yaml says which version collects a source

Date: 2026-12-23 · Status: proposed (waits for the owner's review; nothing is switched) · Extends ADR 0049 and replaces
its steps for switching Greenhouse

## Context
With stage 2 of the rewrite, Rust can collect every source. ADR 0049 switched a source by disabling it for Python.
The self-check watches only enabled sources, so a source that Rust stopped collecting would have gone unnoticed.

## Decision
Each source has `engine: python` (the default) or `engine: rust`.
* `jobpipe run collect` takes the enabled sources with `engine: python`, `jobpipe-rs run collect` those with
  `engine: rust`, both in the order of the file. `--sources a,b` runs the named ones in either version, as before.
* The source stays `enabled`, so the self-check, `/sources` and the health alerts see it as before: both versions
  write the same `source_runs`.
* The Rust command follows the config by itself: without a source set to `rust` it collects nothing.

## Switching a source, and back
After the owner's yes, for each step:
1. The binary built by CI is copied to the VM. `jobpipe-rs check` reads the config and the schema and writes nothing.
2. A unit of its own runs `jobpipe-rs run collect` on the schedule of `collect`, under the same `heavy.lock`.
   (A second `ExecStart` would not run after a failed first one.) No unit is installed by this ADR.
3. `engine: rust` for one source, `greenhouse` first. After a quiet week, the others.
4. Back: `engine: python`. The rows are the same, so there is nothing to convert.

The Python release that knows `engine` must be on the VM first: the config refuses fields it does not know.

## Measured
All 13 sources with recorded real answers (2026-12-23), the whole command, the same laptop and method as in ADR 0049.
Usual run: 52,000 jobs stored, 1 listed job in 50 new, median of 3. First run: an empty database, measured once.

| | peak MB | CPU s | wall s |
|---|---|---|---|
| usual run, Python | 252.4 | 10.38 | 13.54 |
| usual run, Python with one query changed (PR 175) | 252.4 | 4.72 | 6.53 |
| usual run, Rust | 29.0 | 3.40 | 4.90 |
| first run, Python | 285.4 | 89.72 | 110.37 |
| first run, Rust | 63.6 | 30.42 | 46.99 |
| usual run without Greenhouse, Python | 150.1 | 3.78 | 6.53 |
| the same with one query changed | 150.5 | 2.24 | 3.44 |
| usual run without Greenhouse, Rust | 27.8 | 2.05 | 2.61 |

* With PR 175 merged, Rust saves little CPU: 1.4 times on all sources, a tenth without Greenhouse. The gain is memory.
* Moving only Greenhouse leaves Python's `collect` at 150 MB. The full gain needs all sources moved.
* With open filters, guessed employer boards are kept in memory for the whole run (479 MB in Rust, 969 in Python on
  an empty database). The example filters let few such jobs through. Real filters were not measured.
* Nothing was measured on the VM.

## Consequences
* Dedupe keeps the source that came first. When the two versions share the sources, "first" is the order of the two
  units, not of the file. A company's own board still beats an aggregator whichever came first.
* `ingest_postings` (job-alert mail) and `ingest_web_scan` (hh pages the worker read) stay in Python, inside its
  processes. With `via: worker`, Rust queues the hh pages and Python parses them.
