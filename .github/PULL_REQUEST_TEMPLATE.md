## What and why

<!-- What does this change do, and why is it needed? Link the issue or ADR if there is one. -->

## How to check

<!-- Commands you ran or steps to verify. -->

## Checklist

- [ ] `uv run pytest -q` passes
- [ ] `uv run ruff check .` passes
- [ ] `uv run python tools/leak_guard.py --all` passes
- [ ] No secrets or personal data in the diff
- [ ] Nothing is sent on the owner's behalf without approval; new external side effects are journaled first
- [ ] Docs or ADR updated if behaviour or architecture changed
