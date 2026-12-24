# jobpipe

A self-hosted job search pipeline for one person: collect vacancies, filter and label them with
LLMs, tailor a CV and cover letter from a fact base, apply through a browser, read replies, draft
answers, track the funnel. You drive it from a Telegram bot. It starts in dry-run mode: nothing is
sent until you turn that off for a platform. After that an application goes out by itself only when every
check passes, and the rest waits for your Approve.

Built to run on a free GCP e2-micro (1 GB RAM) plus a laptop for the browser.
Architecture: [docs/architecture.md](docs/architecture.md) · decisions: [docs/adr/](docs/adr/) ·
setup: [docs/infra.md](docs/infra.md) · parked for later: [docs/TODO.md](docs/TODO.md).

## How it is put together

| where | what runs there | language |
|---|---|---|
| a small VM, always on | the bot, the timers (collect, label, tailor, apply, inbox, digest, backup...), the SQLite database | Python, or Rust to use less memory |
| your laptop, when it is on | the browser worker: fills and submits forms in an off-screen Edge window, reads the job-board pages the VM cannot fetch | Python |
| Telegram | everything you see and tap | |

**Two versions of the VM part.** The project was written in Python (`src/jobpipe`) and then rewritten in Rust (`rust/`),
because Python filled the memory of a 1 GB VM. Both read the same config, database and prompts, and CI checks that they
give the same results. Each unit runs one or the other, and `ops/rust.sh` switches it.

* **Start with Python.** It is the complete version: it creates the database and has every command.
* **Then switch the VM to Rust** if memory is short: [docs/infra.md](docs/infra.md#the-rust-version-optional).
* The laptop worker and the administrative commands exist only in Python, so Python stays installed.

Why and how: [ADR 0049](docs/adr/0049-rewrite-in-rust.md), [ADR 0057](docs/adr/0057-rust-on-the-vm.md),
[the plan with measurements](docs/plan-rust.md).

## Setting it up, in order

1. **Try it locally** (below): no keys, no accounts, nothing is sent.
2. **Create the VM and deploy** ([docs/infra.md](docs/infra.md)): a Telegram bot token, a free Gemini key.
3. **Describe yourself and what you look for:** the files in the next table.
4. **Let it collect and label for a day**, look at `/todo` in the bot, adjust the filters.
5. **Connect the laptop worker**, check dry runs, then turn them off one platform at a time (`/dryrun hh off`).
6. Optional: job mail from Gmail, free slots from your calendar, the Rust version.

| file in `JOBPIPE_HOME` | what you write there |
|---|---|
| `config/settings.yaml` | your Telegram id, time zone, limits per run |
| `config/sources.yaml`, `config/companies.yaml` | which job boards and company boards to read |
| `config/filters.yaml` | words and rules that keep or drop a vacancy |
| `config/policy.yaml` | what may go out by itself, how forms answer visa and salary questions, daily caps |
| `config/protected.yaml` | companies that are never applied to automatically |
| `config/llm.yaml` | LLM providers and their limits |
| `kb/profile.yaml`, `kb/facts.yaml`, `kb/answers.yaml` | your contacts, the facts a CV may use, your answers to form questions |

## Ground rules (enforced in code)

* Every CV line, letter and answer comes from your fact base; unmatched claims block the item.
* Applications are submitted automatically only when every check passes (not a protected company,
  every question answered from your KB, truth gate passed, dry run off, daily cap left); otherwise
  the job waits in `/todo` or its form questions wait in `/questions`, each asked once (ADR 0028, 0030).
* Code never answers a person: approved replies become Gmail/Telegram drafts that you send; sensitive questions get
  your own answer or a placeholder. The one mail it sends is an application with your CV, to a posting that asks for
  one by e-mail (ADR 0047), under the same checks.
* One application per vacancy, ever. Every external side effect is journaled before it happens.
* Everything carries an attention tag (`ok` / `needs_human` / `not_ok`), so you see what needs you.
* Old detail is deleted or compacted to a resolution every night: the VM has 1 GB RAM.
* `/pause` stops everything within 10 seconds. `DRY_RUN` is on per platform until you turn it off.
* `/mute 2h` is quiet without stopping: messages are held and come as one list, the worker shows no window.
* A visible captcha is first tried by a free local solver (checkbox click, then an open-source
  vision agent — nothing is bought or outsourced); if it cannot clear it, the browser window comes
  to you. 2FA and other security checks stay yours. No solving services, proxies or fingerprint tricks.
* Secrets and personal data never enter this repo (see below).

## Your data stays out of the repo

The repo holds code, prompts and `config.example/`. Everything personal lives in `JOBPIPE_HOME`
(default `~/.jobpipe`): config, the fact base, the database, and `leakguard.txt`, a list of private
strings the pre-commit hook refuses to commit.

```bash
git config core.hooksPath .githooks   # once per clone: enables the leak guard
```

## Local quick start

```bash
uv sync
uv run jobpipe init                     # creates ~/.jobpipe with example config
uv run jobpipe task add selftest.ok
uv run jobpipe run queue
uv run jobpipe status
```

With a Gemini key in `~/.jobpipe/secrets.env`: `uv run jobpipe llm ping`.
With a bot token and `telegram.owner_id`: `uv run jobpipe bot`, then `/status` in Telegram.

## Deploy

See [docs/infra.md](docs/infra.md). In short, on a fresh Debian 13 VM as root:

```bash
git clone https://github.com/zhandosayupov/job-pipeline.git /tmp/jp && bash /tmp/jp/ops/provision.sh
```

The VM runs Python after this. To switch it to Rust: [docs/infra.md](docs/infra.md#the-rust-version-optional).

## Commands

The Rust binary `jobpipe-rs` has the commands the VM runs: `bot`, `run queue|collect|label|tailor|apply|inbox|digest|retention`,
`backup`, `selfcheck`, and `check` (config and schema, writes nothing). Everything else in this table is Python only.

| command | what |
|---|---|
| `jobpipe init` | create `JOBPIPE_HOME`, copy example config, migrate |
| `jobpipe bot` | resident bot + `/healthz` (systemd: `jobpipe-bot.service`) |
| `jobpipe run queue` | drain due tasks, exit (timer: every minute) |
| `jobpipe task add TYPE [--payload JSON] [--key K]` | enqueue; same key returns the existing task |
| `jobpipe task list [--status dead]` | inspect the queue |
| `jobpipe pause` / `resume` / `status` | same as the bot commands |
| `jobpipe llm ping` | one call through the LLM router |
| `jobpipe run collect [--sources a,b] [--dry-run]` | fetch sources, prefilter, dedupe (timer: every 3 h, 08–23) |
| `jobpipe run label [--limit N]` | LLM labeling + shortlist + one summary (timer: every 10 min, Nice=19) |
| `jobpipe run tailor [--limit N]` | CV + letter for application drafts (timer: every 5 min, Nice=19; `settings.tailor.per_run`) |
| `jobpipe kb check [--dir D]` | validate the knowledge base, run the truth gate over it |
| `jobpipe run apply [--limit N]` | send approved applications to the worker (timer: every 20 min, weekdays 10–18) |
| `jobpipe run inbox` | read job mail, triage, drafts (timer: every 15 min, 08–23) |
| `jobpipe worker [--browser offscreen\|visible\|headless] [--login PLATFORM]` | the laptop browser worker (Edge via `JOBPIPE_BROWSER_CHANNEL`) |
| `jobpipe tunnel` / `jobpipe userbot` | laptop: SSH tunnel to the worker API; Telegram userbot |
| `jobpipe kb check\|extract` · `jobpipe selfcheck` · `jobpipe backup --verify` | KB tools, hourly checks, restore test |
| `jobpipe run digest [--dry-run]` | daily digest to Telegram (timer: 09:00) |
| `jobpipe jobs list [--state S]` / `jobs dropped` | inspect jobs, audit the filters |
| `jobpipe jobs regate [--dry-run]` | apply the hard gates (years, seniority, legal) to the existing shortlist |
| `jobpipe funnel [--by level,years,...]` | answer rate of sent applications by platform, track, level, legal, years, score, posting age, delivery (how many got an "application received" mail); submit_unknown on its own line |
| `jobpipe backup` | online SQLite backup (timer: 03:00 Almaty) |
| `jobpipe run retention [--dry-run]` | delete / compact old rows (timer: 04:00 Almaty) |
| `jobpipe effects list` / `effects resolve KEY done\|failed\|reset` | settle actions whose outcome is unknown |

## Development

```bash
uv run pytest -q
uv run ruff check .
uv run python tools/leak_guard.py --all

# the Rust version, on Linux or WSL (rustup installs the toolchain named in rust/rust-toolchain.toml)
cd rust && cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test && cargo build --release
cd .. && uv run python rust/tools/compare.py          # both versions on the same data; also compare_commands.py, compare_bot.py
```

A change of behaviour goes into both versions. `CLAUDE.md` has the rules every change follows.

License: MIT.
