"""ExecCondition of jobpipe-queue.service (ADR 0040): start the queue runner only when it has work.

The queue timer fires every minute, and `jobpipe run queue` imports the whole project: about 1.8 s of CPU and
35 MB on the 1 GB VM, 1436 times a day, for 3 tasks in that day (2026-12-13), 42% of all the VM's CPU, and a
process start that lands on top of whatever else is running. The tasks the VM handles itself are rare (the laptop
worker leases the rest through the API). This check needs only the standard library and takes about 0.04 s.

Exit code 3 means "nothing to do". Every other code, a crash or a missing file means "run the queue", as before:
a broken check must never stop the queue. The unit turns code 3 into systemd's skip (not a failure).
"""
from __future__ import annotations

import os
import sqlite3
import sys
from datetime import UTC, datetime, timedelta
from pathlib import Path

NOTHING_TO_DO = 3
# Task types the VM's queue runner handles itself (jobpipe.workers.handlers.HANDLERS); the laptop worker leases the
# others through the API. tests/test_ops.py fails when this list and HANDLERS differ.
HANDLED = ("selftest.ok", "selftest.fail", "selftest.sleep", "llm.ping", "inbox.draft", "inbox.reply",
           "inbox.process", "question.llm", "apply.email")
# A run also reaps vanished runs, turns orphaned side effects into unknown ones and sets the `last_run.queue` mark the
# self-check reads (limit 30 min): never longer than this without one.
IDLE_FLOOR_S = 300
_FMT = "%Y-%m-%dT%H:%M:%S.%fZ"          # jobpipe.clock.iso: the tables compare as plain text


def due(conn: sqlite3.Connection, now: datetime) -> str | None:
    """Why the queue runner should start now, or None when it would find nothing to do."""
    stamp = now.strftime(_FMT)
    marks = ", ".join("?" for _ in HANDLED)
    if conn.execute(f"SELECT 1 FROM tasks WHERE status = 'pending' AND next_run_at <= ? AND type IN ({marks}) "
                    "LIMIT 1", (stamp, *HANDLED)).fetchone():
        return "a task is due"
    if conn.execute("SELECT 1 FROM tasks WHERE status = 'running' AND lease_until < ? LIMIT 1",
                    (stamp,)).fetchone():
        return "a lease expired"
    # What the runner tells the owner about. An hh_raise look that failed costs nothing to repeat: not told (ADR 0040).
    if conn.execute("SELECT 1 FROM side_effects WHERE status = 'unknown' AND notified_at IS NULL "
                    "AND kind != 'hh_raise' LIMIT 1").fetchone():
        return "an unknown outcome is not told yet"
    row = conn.execute("SELECT value FROM control WHERE key = 'last_run.queue'").fetchone()
    if row is None or str(row[0]) < (now - timedelta(seconds=IDLE_FLOOR_S)).strftime(_FMT):
        return "no run for 5 minutes"
    return None


def main() -> int:
    home = os.environ.get("JOBPIPE_HOME", "/var/lib/jobpipe")
    uri = Path(home, "data", "jobpipe.db").resolve().as_uri() + "?mode=ro"
    try:
        conn = sqlite3.connect(uri, uri=True, timeout=5.0)
        try:
            why = due(conn, datetime.now(UTC))
        finally:
            conn.close()
    except Exception as e:                    # cannot tell: run the queue
        print(f"queue-due: cannot tell ({type(e).__name__}: {e}); starting the queue", file=sys.stderr)
        return 0
    if why is None:
        return NOTHING_TO_DO
    print(f"queue-due: {why}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
