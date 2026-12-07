# Contributing to jobpipe

jobpipe is a self-hosted job search pipeline built for one person. Issues and pull requests are welcome, but the scope is narrow and the rules below are enforced in code, so please read them before you open a PR.

## Ground rules

- Nothing goes out on the owner's behalf without an explicit Approve. Code never sends a message: approved replies become drafts.
- One application per vacancy, ever. Every external side effect is journaled before it happens.
- No captcha solvers, proxies or fingerprint tricks. Captcha, 2FA and security checks go to the human.
- Secrets and personal data never enter this repo. Personal files live in `JOBPIPE_HOME` (default `~/.jobpipe`).

## Setup

```bash
git config core.hooksPath .githooks   # once per clone: enables the leak guard
uv sync
uv run jobpipe init                   # creates ~/.jobpipe with example config
```

## Before you open a pull request

```bash
uv run pytest -q
uv run ruff check .
uv run python tools/leak_guard.py --all
```

All three must pass.

## Pull requests

- Keep each pull request small and focused, and explain why the change is needed.
- Design decisions are recorded in `docs/adr/`. If your change alters behaviour or architecture, update the docs in the same pull request.
- Fill in the pull request template.

## Bugs, ideas and questions

- Bugs and feature ideas: open an issue and use one of the templates.
- Security problems: do not open a public issue, see [SECURITY.md](SECURITY.md).
- Conduct: see [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
