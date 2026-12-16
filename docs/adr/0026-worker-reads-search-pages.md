# 0026. The laptop worker reads job-board search pages the VM cannot fetch

Date: 2026-12-01 · Status: accepted · Extends ADR 0006 and ADR 0012

## Context
hh's API answers 403 to the VM, because its address is in a data centre. The owner agreed to read hh
through the browser on the laptop instead, the one the worker already uses to apply.

## Decision
* A source whose sources.yaml params say `via: worker` makes no request from the VM. Each collect run
  queues one `scan.web` task per source per hour, holding the search URLs (`hh_search_urls`).
* Only the laptop worker leases `scan.web`; the VM runner has no handler for it.
  * The worker opens each URL, one page at a time and a few seconds apart. It uses the platform's
    logged-in profile (`profiles/hh`).
  * It sends back only the page's state block (`HH-Lux-InitialState`), or the HTML when that block
    is missing.
* The VM parses the pages (`parse_hh_search`, pure, unit-tested). The postings then go through the
  usual prefilter, dedupe and run record (`Collector.ingest_web_scan`).
* A captcha or bot check stops the scan. The source is recorded as `blocked` and the owner is
  alerted by the source-health check. Nothing is bypassed (ADR 0012).
* The same gates as applying apply: the worker works on AC power when the owner is idle, and it
  honours the pause flag. Reading pages has no external side effect, so it reserves no
  side-effect key.
* `JOBPIPE_BROWSER_CHANNEL` (worker.env, e.g. `msedge`) runs the installed browser instead of
  Playwright's bundled Chromium. On the owner's Windows build the bundled Chromium cannot start.

## Consequences
* hh vacancies arrive only while the laptop is on and idle, so a scan queued during a busy hour waits.
* If hh changes its page state, the parser raises an error, and the source shows `error` in
  selfcheck rather than silently returning nothing.

## Update (2026-12-01)

The worker no longer waits for AC power or an idle owner by default (ADR 0006 update), so hh scans
run whenever the laptop is on and the worker is running.
