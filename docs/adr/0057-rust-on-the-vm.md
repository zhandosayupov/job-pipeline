# 0057. Rust runs on the VM; one command switches a unit back

Date: 2026-12-24 · Status: accepted (the owner, 2026-12-24) · Extends ADR 0049, 0050, 0051, 0056

## Context
Every part that runs on the VM exists in both versions, with equal answers in the comparisons. The owner asked to try the
Rust version there and to keep it if it works. They did not want a second bot for a trial, so the bot was switched on its
own token.

## Decision
- **`ops/rust.sh` switches a unit** with a drop-in, `jobpipe-NAME.service.d/rust.conf`, that puts `/opt/jobpipe-rs/jobpipe-rs`
  in place of the Python command. For `collect` it also sets `engine` of every source and keeps the previous
  `sources.yaml` beside it. `on NAME`, `off NAME`, `all`, `status`.
- **Order of the switch:** what only reads or cleans up, then `label`, `queue`, `collect`, then `inbox`, `tailor`, `apply`,
  the bot last. After each one its first run was read in the journal.
- **Python stays installed** and is what a unit returns to. It is deleted part by part after a quiet week, as in the plan.
- **A deploy keeps the switch.** `provision.sh` replaces unit files, not drop-ins. Python still owns the schema, and the Rust
  binary refuses a schema it does not know, so a deploy that adds a migration needs a new binary first. `provision.sh`
  runs the binary's `check` at the end and says so when it fails.
- **The binary is built in CI or on the laptop**, never on the VM. `install` checks the config and the schema with the new binary
  before it replaces the old one, which stays as `jobpipe-rs.old`.

## Found by the switch
Two things that no comparison could show, because the answers were right and only the live data made them slow:
- **`run apply` took 14 s of CPU**, twice what Python takes. The saved answers hold hundreds of patterns, and each was
  compiled again for every form question; Python keeps compiled patterns. Most are plain sentences, so they are now
  matched without the regex engine (`kb.rs: plainly`), with a test that both ways agree: 2.4 s.
- **Every command ended with 1.2 GB of reads**, in both versions. The dashboard counts the shortlist, and that query looked
  for an application of each job in a table without an index on `job_id`. It now collects those ids once: the query went
  from 0.47 s to 6 ms with the same rows, in Python too.

## Measured
See the table in [the plan](../plan-rust.md#on-the-vm).
