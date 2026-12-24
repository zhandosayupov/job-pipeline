# jobpipe architecture

Status: accepted for S0 (2026-11-26), updated 2026-12-01 (live auto-apply). Changes to a boundary add an ADR in `docs/adr/`.

jobpipe runs one person's job search end to end: it collects vacancies, filters and labels them,
tailors a CV and cover letter from a fact base, applies through a browser, reads replies, drafts
answers and tracks the funnel. The owner drives it from one Telegram bot. Applications go out
automatically (L2) only when every check passes (ADR 0016); messages to people always need an
explicit Approve.

## 1. Context

```mermaid
flowchart LR
  owner(["Owner<br/>Telegram"])
  subgraph jobpipe["jobpipe"]
    core["Core on VM"]
    worker["Worker on laptop"]
  end
  boards["Job sources<br/>ATS JSON, aggregators,<br/>t.me/s, HN, LinkedIn search"]
  llm["LLM providers<br/>Gemini, Groq, Cerebras,<br/>OpenRouter, Mistral"]
  gmail["Gmail (IMAP)"]
  sites["hh.kz, ATS forms,<br/>any site with Apply"]
  chats["Recruiter chats<br/>(Telegram, hh)"]
  gcs["GCS backup"]

  owner <-->|"commands, approval cards"| core
  core -->|"fetch"| boards
  core -->|"prompts, no secrets"| llm
  core -->|"read, create drafts"| gmail
  worker -->|"pull tasks, push results"| core
  worker -->|"read search pages, fill, submit"| sites
  worker -->|"read, send approved"| chats
  core -->|"encrypted nightly"| gcs
```

## 2. Containers and process model

```mermaid
flowchart TB
  subgraph vm["VM: GCP e2-micro, 1 GB RAM + 2 GB swap"]
    bot["jobpipe-bot.service<br/>resident, ~60 MB<br/>Telegram bot, /healthz, worker API, kill switch"]
    timers["systemd timers (oneshot)<br/>queue, collect, label, tailor, apply, inbox,<br/>digest, selfcheck, backup, retention"]
    db[("SQLite WAL<br/>$JOBPIPE_HOME/data/jobpipe.db")]
    bot --- db
    timers --- db
  end
  subgraph laptop["Owner laptop (Windows, autostart)"]
    agent["worker-agent<br/>~30 MB idle, BELOW_NORMAL"]
    chromium["Edge (JOBPIPE_BROWSER_CHANNEL)<br/>off-screen window, shown only<br/>for a captcha or a code"]
    userbot["Telethon userbot<br/>(secondary account)"]
    agent --> chromium
    agent --> userbot
  end
  agent -->|"long-poll over an SSH tunnel<br/>(or Tailscale)"| bot
```

* **One resident process** (`jobpipe bot`) holds what must react instantly: the Telegram bot, the
  pause flag, `/healthz` and, from S4, the worker API. Everything else is a **oneshot** command
  started by a systemd timer: it runs, writes to SQLite, exits. Between runs it costs no memory.
  See [ADR 0001](adr/0001-process-model.md).
* **The browser worker and the userbot run on the owner's laptop**, which has a residential KZ IP
  and enough RAM for a browser. The worker drives the installed Edge in a normal window kept off
  the screen; it shows the window only when the owner must solve a captcha or enter a code, works
  on battery too and does not wait for the owner to be idle (`--min-idle 0` by default). The laptop is behind NAT, so the worker pulls tasks from the core.
  Where the browser runs is a config value, not a code change. See [ADR 0006](adr/0006-browser-worker-pull.md).
* **One Telegram bot** for everything: commands, approvals, alerts, worker status and, later, the
  approval Mini App (a Mini App is attached to the same bot). See [ADR 0013](adr/0013-single-telegram-bot.md).
  The bot stays quiet: one summary per run instead of a card per job, a `/todo` queue the owner taps
  through, `/questions` for form questions, and a pinned dashboard ([ADR 0028](adr/0028-quiet-bot-one-decision.md)).

## 3. Code layout (ports and adapters)

```
src/jobpipe/
  domain/      states (transition tables), models, errors. No I/O.
  ports/       Protocols: LLMTransport, Notifier
  adapters/
    storage/   sqlite: connection, migrations, repositories
    llm/       openai_compat (Gemini, Groq, Cerebras, OpenRouter, Mistral)
    notifier/  telegram (Bot API over httpx, used by oneshot jobs)
    sources/   one module per source family (S1)
    inbox/     gmail_imap (IMAP, read-only + drafts), mail (parse, reply drafts) (S5)
    http.py    polite HTTP client: pacing, robots.txt, stop on 403/429
  services/    events + transition(), queue, LLM router, control (pause/kill), policy, label, tailor,
               forms, questions, apply, inbox, cards (/todo), dashboard, retention, selfcheck, ...
  workers/     queue runner and task handlers (VM)
  api/         worker API served by the bot process (S4); fetches the e-mailed code for the worker
  worker/      laptop side: agent, page (Playwright + Edge), appliers (greenhouse, lever, ashby, hh,
               generic), scan (search pages, ADR 0026), tunnel, userbot
  bot/         aiogram app, owner-only middleware, status rendering
  config/      pydantic settings loaded from YAML + secrets.env
  cli.py       `jobpipe ...` entry point
```

`rust/` is the same program being rewritten part by part ([ADR 0049](adr/0049-rewrite-in-rust.md),
[plan](plan-rust.md)). Since 2026-12-24 it runs on the VM; `ops/rust.sh` switches a unit
between the versions ([ADR 0057](adr/0057-rust-on-the-vm.md)):

```
rust/crates/
  jobpipe-core/     clock, config, SQLite, events + transition(), pause and runs, HTTP, notifier, log
  jobpipe-collect/  all sources, deep links, text signals, prefilter, dedupe, protected pool
  jobpipe-services/ LLM router, label, queue runner, digest, retention, backup, self-check
  jobpipe-apply/    knowledge base, truth gate, policy, form answers, limits, cards, dashboard, CV rendering
  jobpipe-mail/     e-mail, IMAP, SMTP, calendar, triage
  jobpipe-bot/      the resident bot: Telegram, /healthz, the laptop worker's API
  jobpipe-cli/      the `jobpipe-rs` binary
```

Rules: `domain` imports nothing from the project. `services` depend on `ports` and on the storage
repositories, never on a concrete external adapter. Adapters are chosen in one place (`cli.py` /
the bot's startup) from config.

## 4. Where data lives

The repository is public and holds only code, prompts and example config. Everything personal
lives in `JOBPIPE_HOME` (default `~/.jobpipe`, on the VM `/var/lib/jobpipe`):

```
$JOBPIPE_HOME/
  config/      settings.yaml, llm.yaml, policy.yaml, protected.yaml, companies.yaml, sources.yaml
  kb/          facts.yaml, answers.yaml, CV templates (S3)
  data/        jobpipe.db, backups/, artifacts/ (PDFs, screenshots)
  leakguard.txt  private strings that must never be committed (email, phone, ...)
```

Secrets are in `/etc/jobpipe/secrets.env` on the VM (mode 600, owner `jobpipe`) or
`$JOBPIPE_HOME/secrets.env` locally. They are never logged, committed or sent to an LLM.
See [ADR 0005](adr/0005-public-repo-private-home.md).

## 5. Data model (SQLite)

| table | purpose |
|---|---|
| `schema_migrations` | applied migration versions |
| `events` | append-only log of every state change and notable action; funnel metrics are computed from it |
| `jobs` | one row per vacancy: `state`, source, kind, company, title, url, location, country, posted_at, `fingerprint`, `drop_rule`, `duplicate_of`, `last_seen`, `digested_at`; description and signals in `data_json` |
| `source_runs` | one row per source per collect run: status, fetched, new, kept, dropped, closed, errors |
| `source_cursors` | per-source cursors (e.g. last Telegram post id per channel) |
| `applications` | one row per (job) application, `state`, unique `idempotency_key`; `data_json` is read and written only through `services.app_data.ApplicationData` (typed fields, unknown keys kept) |
| `conversations` | one row per thread with a recruiter (Gmail thread or Telegram chat), `state`, linked `application_id`, the current draft in `data_json` |
| `messages` | job-related mail and chat messages only: headers, category, triage, body (dropped after 120 days); `processed_at` (S5, [ADR 0023](adr/0023-inbox.md)) |
| `workers` | laptop worker and userbot heartbeats (S4) |
| `tasks` | the queue: type, payload, status, attempts, `reclaims`, `next_run_at`, lease, unique `idempotency_key`, `last_error` |
| `side_effects` | key stored **before** any external action; status `planned → done / unknown / failed`; `notified_at` for unknown-outcome alerts |
| `control` | key/value switches: `paused`, `dry_run.<platform>` |
| `runs` | each oneshot run: command, pid, `proc_start` (pid-reuse guard), host, start/finish, status. Used by the kill switch |
| `llm_calls` | cost and usage ledger: provider, model, task, prompt version, tokens, latency, status |
| `llm_daily` | daily roll-up of `llm_calls` older than the retention window |
| `provider_state` | cooldown and circuit-breaker state per target (`provider` or `provider/model`, ADR 0004) |

Old rows are deleted or compacted to their resolution daily ([ADR 0018](adr/0018-retention.md)).

Migrations are numbered SQL files in `src/jobpipe/adapters/storage/migrations/`, applied in a
transaction at startup. Storage sits behind repositories so SQLite can later be swapped for
Postgres. See [ADR 0002](adr/0002-sqlite.md).

## 6. State machines

Every transition goes through `services.events.transition()`, which checks the transition table,
updates the row only if it is still in the expected state, and writes an `events` row in the same
transaction.

```mermaid
stateDiagram-v2
  direction LR
  [*] --> discovered
  discovered --> prefiltered
  discovered --> dropped
  prefiltered --> labeled
  prefiltered --> dropped
  labeled --> shortlisted
  labeled --> skipped
  shortlisted --> skipped
  discovered --> closed
  prefiltered --> closed
  labeled --> closed
  shortlisted --> closed
  skipped --> closed
```

`protected` is a routing flag on a job, not a state: a protected job is labeled like any other,
then goes to the protected funnel and never gets an automatic application.

```mermaid
stateDiagram-v2
  direction LR
  [*] --> draft
  draft --> tailoring
  tailoring --> ready
  tailoring --> draft
  ready --> filling
  filling --> submitting: auto (L2)
  filling --> awaiting_approval: needs owner (L1)
  filling --> apply_failed
  awaiting_approval --> submitting
  awaiting_approval --> tailoring: edit
  submitting --> applied
  submitting --> apply_failed
  submitting --> submit_unknown
  submit_unknown --> applied
  submit_unknown --> apply_failed
  apply_failed --> filling
  applied --> replied
  applied --> rejected
  applied --> ghosted
  ghosted --> replied
  replied --> screening
  replied --> interview
  replied --> rejected
  screening --> interview
  screening --> rejected
  screening --> ghosted
  interview --> offer
  interview --> rejected
  interview --> ghosted
```

Any non-terminal application state can also go to `withdrawn`. `filling → submitting` is
auto-apply when every check passes ([ADR 0016](adr/0016-auto-apply.md)); otherwise
`filling → awaiting_approval → submitting` is the two-phase submit with the owner's Approve
([ADR 0007](adr/0007-two-phase-submit.md)).

```mermaid
stateDiagram-v2
  direction LR
  [*] --> new
  new --> triaged
  triaged --> draft_ready
  triaged --> waiting: no reply needed
  draft_ready --> triaged: regenerate
  draft_ready --> approved
  approved --> sent
  sent --> waiting
  waiting --> new: inbound message
```

### Attention tags

Every state (and every task and side-effect status) carries one tag, so `/status` and the Mini App
can show what needs the owner ([ADR 0017](adr/0017-attention-tags.md)):

| tag | meaning | states |
|---|---|---|
| `ok` | moving along | everything not listed below |
| `needs_human` | waiting for the owner | application: awaiting_approval, apply_failed, submit_unknown, replied, screening, interview, offer · conversation: draft_ready · protected job on the shortlist · dead task · unknown side effect |
| `not_ok` | ended badly or filtered out, already handled | job: dropped, skipped, closed · application: rejected, ghosted, withdrawn · failed side effect |

## 7. Task queue

`tasks` rows are leased with one atomic `UPDATE ... RETURNING`. A lease has an owner and an
expiry; an expired lease returns the task to `pending` and counts a reclaim, and a task that kills
its runner `max_reclaims` times is dead-lettered. Failures reschedule with exponential
backoff and equal jitter (`delay = d/2 + rand(0, d/2)`, `d = min(cap, base·2^(attempt-1))`).
After `max_attempts` the task becomes `dead` and the owner gets a Telegram alert. Enqueueing with
an existing `idempotency_key` returns the existing task instead of creating a second one.
See [ADR 0003](adr/0003-task-queue.md).

## 8. Kill switch

`/pause` sets `control.paused=1`, then sends SIGTERM to every process listed as running in `runs`
(skipping any pid whose recorded start time no longer matches: a reused pid) and SIGKILL to any
still alive after 8 s. The runner's SIGTERM handler only sets a flag; handlers stop at the next
`ctx.guard()`. Runners check the flag before every task and before any side effect; a timer
started while paused exits at once. External side effects first write a `side_effects` row as
`planned`; a run killed mid-action leaves it `planned`, and the next run marks it `unknown`,
alerts the owner until the alert is delivered, and never retries it. The owner settles it with
`jobpipe effects resolve KEY done|failed|reset`. See [ADR 0014](adr/0014-kill-switch.md).

`/mute` is the gentler switch: the work goes on, but the owner is not disturbed. Messages are held and come as one
digest when the quiet ends, and the worker shows no window. See [ADR 0037](adr/0037-mute-mode.md).

A failed application is not a message either: the failures since the last summary are a block in the morning digest
(`/failures` shows it on demand). Only what the owner can fix at once is told at once, once per site a day: a captcha,
a sign-in, a refusal. See [ADR 0038](adr/0038-failures-in-the-digest.md).

## 9. LLM router

`services.llm_router.Router.complete(task, variables, schema=..., personal=...)`:

1. Load the prompt `prompts/<task>/<version>.md` (version from `llm.yaml`), fill variables.
2. If `personal`, replace configured personal values with placeholders (`{{NAME}}`, ...) when
   `pii_redaction: required`, and skip providers marked `trains_on_data` unless allowed.
3. Walk the task's provider chain. Skip a provider in cooldown, with an open circuit breaker, or
   without quota left (RPM/RPD/TPM/TPD counted from `llm_calls`).
4. Call it. 429 → cooldown until `retry-after`, next provider. 5xx/timeout → one retry with
   backoff, then next provider. N consecutive failures → breaker open for X minutes.
5. Validate structured output with pydantic; one repair attempt, then the next provider; when the
   chain is exhausted raise `LLMUnavailable` (the queue then retries or dead-letters).
6. Restore placeholders and record the call in `llm_calls` with the prompt version.

See [ADR 0004](adr/0004-llm-router.md).

## 10. Scheduling (Asia/Almaty)

| command | timer | where |
|---|---|---|
| `run queue` | every minute, started only when it has work or five minutes have passed (ADR 0040) | VM |
| `run collect` | every 2 h, around the clock (owner, 2026-12-05); heavy: takes the lock below | VM |
| `run label` | every 10 min, around the clock, `Nice=19` (stops at the LLM quota) | VM |
| `run digest` | 09:00 | VM |
| `run tailor` | every 5 min, around the clock, `Nice=19`; `settings.tailor.per_run` drafts, `tailor.llm_plan` | VM |
| `run apply` (schedule) + worker phases | every 15 min, round the clock (ADR 0022, amended 2026-12-05); also asks for the hh resume raise about every 30 min (ADR 0039), not while hh's captcha holds it (ADR 0041) | VM + laptop |
| `run inbox` | every 15 min, round the clock (S5; owner, 2026-12-05) | VM |
| `selfcheck` | hourly | VM |
| `backup` | 03:00 | VM |
| `run retention` | 04:00 | VM |

Timers use `OnCalendar=` with `Asia/Almaty` (label, tailor and the minutely queue need no zone);
the units live in `ops/systemd/` and are installed by `ops/provision.sh`.

The 1 GB VM runs one heavy job at a time: `collect`, `tailor`, `inbox`, `backup` and `retention` share one `flock`
(`/var/lib/jobpipe/heavy.lock`); the frequent ones skip a busy tick, the daily ones wait. The queue unit's
`ExecCondition` (`ops/queue_due.py`) skips a start that would find nothing. See
[ADR 0040](adr/0040-vm-starts-only-its-work.md).

## 11. Safety rules in code

* Truth gate: CVs are assembled from fact ids; free text is validated claim by claim (S3, ADR 0008).
* Autonomy per action in `policy.yaml`. Applications default to L2: submitted automatically when
  every check passes (not protected, all questions answered from the KB, truth gate passed, no
  similar application, dry run off, daily cap left; an empty `daily_caps` means no cap), otherwise
  the owner decides in `/todo` or answers the form's questions once in `/questions`
  ([ADR 0016](adr/0016-auto-apply.md), [ADR 0027](adr/0027-auto-approve-threshold.md),
  [ADR 0030](adr/0030-form-questions-asked-once.md)). The LLM never picks a form option on its own: it repeats the
  owner's answer to the same question or writes text the truth gate can check
  ([ADR 0044](adr/0044-llm-never-picks-an-option.md)). Messages default to L1; L2 only after 20 clean approvals
  and never for sensitive topics.
* Idempotency: one application per (company, vacancy) forever; cooldowns only where configured;
  similar roles at the same company produce a warning ([ADR 0009](adr/0009-idempotency.md)).
* `DRY_RUN` defaults to true per platform; flipping it is an explicit command.
* Code never sends a message: approved replies become Gmail or Telegram drafts the owner sends;
  sensitive questions get the owner's verbatim answer or a placeholder, never generated text
  ([ADR 0023](adr/0023-inbox.md)).
* The worker never works on a captcha: its window comes on screen for the owner; 2FA and other security
  checks are the owner's too ([ADR 0059](adr/0059-no-captcha-solver.md)).
  An e-mailed security code (Greenhouse) is found in the mailbox (only mail newer than the submit
  click) and entered at once; the owner is told what was entered. No solving services, proxies or
  fingerprint changes ([ADR 0012](adr/0012-captcha-human.md)). A challenge that comes up after the
  submit click is the owner's too: the window comes on screen for up to 5 minutes, and the
  kind of captcha is recorded ([ADR 0036](adr/0036-captcha-after-the-click.md)). A site that refuses the
  token of its own check (Lever: «error verifying your application») is reported as a bot check, not
  waited for: there is no challenge to pass.
* Logs are JSON lines to journald; emails and phone numbers of third parties and every secret value
  are masked by a logging filter ([ADR 0015](adr/0015-logging.md)).

## 12. ADR index

| # | decision |
|---|---|
| [0001](adr/0001-process-model.md) | one resident bot + oneshot jobs on systemd timers |
| [0002](adr/0002-sqlite.md) | SQLite in WAL mode with numbered SQL migrations behind repositories |
| [0003](adr/0003-task-queue.md) | task queue in SQLite: leases, backoff with jitter, dead-letter, idempotency keys |
| [0004](adr/0004-llm-router.md) | LLM router with per-task provider chains, quotas, cooldowns, breaker |
| [0005](adr/0005-public-repo-private-home.md) | public repo, private data in JOBPIPE_HOME, leak guard |
| [0006](adr/0006-browser-worker-pull.md) | browser worker and userbot on the laptop, pulling tasks |
| [0007](adr/0007-two-phase-submit.md) | two-phase submit with a fill manifest; `submit_unknown` |
| [0008](adr/0008-tailoring-as-selection.md) | tailoring selects facts; pseudonymize PII before LLM calls |
| [0009](adr/0009-idempotency.md) | one application per vacancy; cooldowns optional per company |
| [0010](adr/0010-gmail-imap.md) | Gmail over IMAP with an app password; drafts via APPEND |
| [0011](adr/0011-linkedin-discovery-only.md) | LinkedIn for discovery only; apply on the company ATS |
| [0012](adr/0012-captcha-human.md) | captcha and security checks are solved by the owner |
| [0013](adr/0013-single-telegram-bot.md) | one Telegram bot for control, approvals, worker status, Mini App |
| [0014](adr/0014-kill-switch.md) | kill switch: DB flag + SIGTERM/SIGKILL of recorded runs |
| [0015](adr/0015-logging.md) | JSON logs to journald with a redaction filter |
| [0016](adr/0016-auto-apply.md) | applications auto-submitted when every check passes; cards are the fallback |
| [0017](adr/0017-attention-tags.md) | attention tags on states: ok / needs_human / not_ok |
| [0018](adr/0018-retention.md) | daily retention: delete old detail, keep resolutions |
| [0019](adr/0019-collection.md) | collection: sources, polite HTTP, prefilter, dedupe, closures, digest |
| [0020](adr/0020-labeling-shortlist.md) | LLM labeling with verified output, shortlist, protected pool, cards, rating |
| [0021](adr/0021-kb-truth-tailoring.md) | knowledge base, deterministic truth gate, tailoring plan, LaTeX, letter, approval |
| [0022](adr/0022-applying.md) | worker API, form resolution on the VM, manifest hash, two-phase submit, appliers |
| [0023](adr/0023-inbox.md) | inbox: job-related mail only, triage, forward-only funnel moves, drafts the owner sends, userbot |
| [0024](adr/0024-selfcheck.md) | hourly selfcheck with one alert per failure, dead-man's switch, restore test, earned reply L2 |
| [0025](adr/0025-scheduling-whatsapp.md) | interview slots from iCal, invites + reminders, WhatsApp via the bot, placeholders from Telegram, kb extract |
| [0026](adr/0026-worker-reads-search-pages.md) | the laptop worker reads job-board search pages the VM cannot fetch (hh via `scan.web`) |
| [0027](adr/0027-auto-approve-threshold.md) | auto-approve threshold for high-scoring jobs |
| [0028](adr/0028-quiet-bot-one-decision.md) | a quiet bot: one summary, `/todo` queue, pinned dashboard |
| [0029](adr/0029-generic-applier.md) | every site is applied to through the browser (generic applier) |
| [0030](adr/0030-form-questions-asked-once.md) | form questions the KB cannot answer are asked once; «🤖 LLM» answers from the KB |
| [0031](adr/0031-captcha-auto-solver.md) | the e-mailed code is entered automatically; its captcha solver is gone (0059) |
| [0032](adr/0032-autonomy-batch-answers-and-page-checks.md) | form questions to the LLM in batches first; `/protected` queue; gone/login/cookie page checks; hh popup; one pinned dashboard |
| [0033](adr/0033-form-answers-by-rule.md) | form questions settled by rule (demographics, worked-at, consent, profile facts) before the LLM |
| [0034](adr/0034-hh-chat-bot-answers.md) | hh chats: employer messages into the inbox (phase 1); answering screening bots later, off by default |
| [0036](adr/0036-captcha-after-the-click.md) | a captcha after the submit click: the owner passes it in the window; the kind of captcha is recorded |
| [0037](adr/0037-mute-mode.md) | `/mute`: messages held and sent as one digest, the worker's windows stay away |
| [0038](adr/0038-failures-in-the-digest.md) | failed applications are a block in the morning digest; only a captcha, sign-in or refusal is told at once, once per site a day |
| [0039](adr/0039-hh-raise-on-hh-clock.md) | the hh resume raise is looked for every half hour, on hh's own 4-hour clock, not once per UTC window |
| [0040](adr/0040-vm-starts-only-its-work.md) | the VM starts the queue only when it has work, runs one heavy job at a time (a lock), and the bot has room (400M) |
| [0041](adr/0041-hh-raise-stops-at-captcha.md) | a resume raise stops at hh's captcha: only confirmed raises are counted, the owner is told once, raising waits 4 h |
| [0042](adr/0042-deep-links-from-public-job-boards.md) | a himalayas or jobicy job opens on the employer's public Greenhouse/Lever/Ashby board when the same job is there |
| [0043](adr/0043-truth-gate-honest-gaps.md) | the truth gate passes honest gap lists, the job's own name and a restated factor; a letter quoting its prompt is blocked |
| [0044](adr/0044-llm-never-picks-an-option.md) | the LLM never picks a form option on its own; unbacked saved answers are set aside |
| [0048](adr/0048-signed-out-hh-hung-tunnel-short-retention.md) | a signed-out hh is told to the owner, a hung ssh tunnel is restarted, retention writes in short transactions |
| [0050](adr/0050-engine-per-source.md) | `engine: python | rust` in sources.yaml says which version collects a source |
| [0051](adr/0051-commands-in-rust.md) | the unit's command says which version runs a timer job; `run queue` stays in Python until stage 5 |
| [0052](adr/0052-known-bugs-and-parked-items.md) | a site where applications fail the same way waits a day; every LLM provider is pinged daily; a filled answer can be kept |
| [0053](adr/0053-gates-before-anything-that-acts.md) | the gates, the mail and the bot's plumbing are ported before anything that acts |
| [0054](adr/0054-live-processes-and-the-postings-salary.md) | live processes are protected for 60 days; daily list of unanswered people; salary from the posting's range |
| [0055](adr/0055-applying-and-mail-in-rust.md) | applying, tailoring, questions and mail are ported as libraries first |
| [0056](adr/0056-the-bot-and-every-command-in-rust.md) | the bot, the worker API and every command run in Rust; each unit is switched on its own |
| [0057](adr/0057-rust-on-the-vm.md) | Rust runs on the VM; `ops/rust.sh off NAME` returns a unit to Python |
| [0058](adr/0058-salary-by-country.md) | without a salary in the posting, the answer is the owner's amount for that country |
| [0059](adr/0059-no-captcha-solver.md) | the worker never works on a captcha: the owner passes it in the window |
