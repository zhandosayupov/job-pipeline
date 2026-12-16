# Plan: v1.0, a jobpipe anyone can install

Status: planned for the week of 2026-12-07; nothing built yet. Parked items: `docs/TODO.md`.

## Goal
A person who does not program downloads one installer, answers a wizard and has the pipeline
running on their own computer, with every setting in a UI. It is not a hosted service: each user
runs their own copy with their own accounts and keys. The repo holds no personal data.

## Non-goals
- No multi-user server, no accounts, no billing.
- The defences stay as they are: no captcha solvers, no bypassing 2FA or bot checks.

## Sprints (one PR each, demo gate as now)

| # | Sprint | Done when |
|---|--------|-----------|
| V0 | **ADR 0035: one-machine mode and packaging** | ADR accepted: what runs where, how the VM mode stays, which packager (Windows first; macOS if cheap) |
| V1 | **Personal-data purge** | `leak_guard` extended (names, phones, e-mails, CV facts, company lists of the owner); code, tests, prompts and docs audited; `config.example/` = empty templates with comments; a synthetic "Jane Doe" fixture only in tests |
| V2 | **One-machine mode** | `jobpipe run` starts collect, tailor, apply, inbox, bot and the browser worker in one process with an in-process scheduler (no systemd, no VM); SQLite in the user's app-data folder; the VM mode unchanged |
| V3 | **Secrets in the OS store** | Telegram token, LLM key, Gmail app password in Credential Manager / Keychain (`keyring`); `secrets.env` still read for the VM |
| V4 | **First-run wizard** (local web page) | Steps with a "Check" button each: Telegram bot (BotFather guide, owner id from the first message), LLM key (a test call), Gmail (IMAP login), CV upload -> KB draft to review, search preferences, sign-in to hh / LinkedIn in the worker's browser |
| V5 | **Settings and dashboard UI** | Screens for policy (threshold, L1/L2, protected companies, salary), filters, sources, answers (`kb/answers.yaml`), a pipeline dashboard with outcomes; writes validated YAML, so the files stay the source of truth |
| V6 | **Installer and updates** | Windows `.exe` installs Python, Playwright and Chromium, a tray icon (start / pause / settings / logs), autostart, self-update from GitHub releases; uninstall keeps or removes the data on request |
| V7 | **Safe defaults and docs** | First N applications need Approve; gates (truth, autonomy, no captcha bypass) cannot be turned off in the UI; a beginner guide with screenshots; a clean-machine test (fresh Windows VM, no Python) |
| V8 | **Release v1.0** | Tag, release notes, README for non-programmers; LinkedIn post |

## Risks
- **Size**: Playwright and Chromium add ~300 MB to the installer; the browser could instead be
  downloaded on first run.
- **The computer must stay on** while the pipeline runs: the dashboard says when it last ran.
- **Sites' terms**: automated applying breaks some sites' rules; the README says so, and hh and
  LinkedIn stay opt-in.
- **LLM cost**: a monthly cap in the settings, with a warning before it is reached.
