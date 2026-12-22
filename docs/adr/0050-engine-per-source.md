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

## Consequences
* Dedupe keeps the source that came first. When the two versions share the sources, "first" is the order of the two
  units, not of the file. A company's own board still beats an aggregator whichever came first.
* `ingest_postings` (job-alert mail) and `ingest_web_scan` (hh pages the worker read) stay in Python, inside its
  processes. With `via: worker`, Rust queues the hh pages and Python parses them.
