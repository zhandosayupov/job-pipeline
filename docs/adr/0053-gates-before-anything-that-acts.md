# 0053. The gates, the mail and the bot's plumbing in Rust, before anything that acts

Date: 2026-12-23 · Status: proposed (waits for the owner's review; nothing is switched) · Extends ADR 0049, 0051

## Context
Stages 4 and 5 (the bot, `tailor`, `inbox`, `apply`) are about 8,500 lines of Python and hold every rule that protects
the owner: the truth gate, `decide_apply()`, at most one submit or send, the pause. One pull request with all of it
could not be reviewed.

## Decision
* **First the parts that decide, read or draw, then the parts that act.** This step brings libraries only. No command,
  task or service uses them yet, so merging them changes nothing on the VM.
* **Three crates.** `jobpipe-apply`: knowledge base, truth gate, policy, form answers, limits, cards, dashboard, CV
  rendering. `jobpipe-mail`: reading and building e-mail, IMAP, SMTP, calendar, triage. `jobpipe-bot`: a small HTTP server
  and Telegram long polling. `jobpipe-mail` and `jobpipe-bot` may use `jobpipe-apply`, never the other way round.
* **The strict side wins where the languages differ.** Rust refuses what it cannot read exactly: a mail with broken
  headers is an error to report, not a guess.
* **No web framework and no async runtime.** The bot serves one owner and one worker; threads and `ureq` are enough. The
  server listens on the address of `settings.yaml: http` and checks the worker's token as Python does.
* **An unknown outcome is a type.** `SendError::Unknown` is separate from `NotSent`, so the caller cannot mistake a
  message that may have left for one that did not.

## How it was compared
Every Python test case of these modules is ported. Beyond them, generators run random inputs through Python and write
the answers down (`tools/rust_golden_{gates,cards,render,mail}.py`); the Rust tests must give the same ones. A small set is
in the repository and runs in CI, larger ones (hundreds to 20,000 cases per kind) ran on the laptop.

## Not checked
Real Gmail, real Telegram, a real tectonic run, and the memory of the finished bot.
