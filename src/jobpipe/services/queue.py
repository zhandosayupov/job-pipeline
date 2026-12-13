"""Task queue in SQLite (ADR 0003): leases, exponential backoff with jitter, dead-letter,
idempotency keys."""
from __future__ import annotations

import json
import random
import sqlite3
from dataclasses import dataclass
from datetime import timedelta
from typing import Any

from ..adapters.storage.db import tx
from ..clock import Clock, iso
from ..config.settings import QueueCfg
from .events import record_event

# last_error of a task that was ended on purpose because a newer one replaced it ("superseded by a newer scan",
# "... fill attempt"): a normal end, not a failure to show the owner.
SUPERSEDED = "superseded by a newer %"


def backoff_delay(attempt: int, base: float, cap: float, rng: random.Random) -> float:
    """Equal-jitter exponential backoff for the given 1-based attempt number."""
    if attempt < 1:
        raise ValueError("attempt is 1-based")
    d = min(cap, base * (2 ** (attempt - 1)))
    return d / 2 + rng.uniform(0, d / 2)


@dataclass(frozen=True)
class Task:
    id: int
    type: str
    payload: dict[str, Any]
    status: str
    attempts: int
    max_attempts: int
    next_run_at: str
    idempotency_key: str | None
    last_error: str | None

    @classmethod
    def from_row(cls, row: sqlite3.Row) -> Task:
        return cls(
            id=row["id"],
            type=row["type"],
            payload=json.loads(row["payload_json"]),
            status=row["status"],
            attempts=row["attempts"],
            max_attempts=row["max_attempts"],
            next_run_at=row["next_run_at"],
            idempotency_key=row["idempotency_key"],
            last_error=row["last_error"],
        )


@dataclass(frozen=True)
class FailOutcome:
    dead: bool
    retry_in_s: float | None
    attempts: int


@dataclass(frozen=True)
class ReclaimResult:
    returned: int
    dead: list[Task]


class Queue:
    def __init__(self, conn: sqlite3.Connection, clock: Clock, cfg: QueueCfg, rng: random.Random | None = None):
        self.conn = conn
        self.clock = clock
        self.cfg = cfg
        self.rng = rng or random.Random()

    # --- producing -------------------------------------------------------------------

    def enqueue(
        self,
        task_type: str,
        payload: dict[str, Any] | None = None,
        *,
        idempotency_key: str | None = None,
        delay_s: float = 0,
        max_attempts: int | None = None,
    ) -> tuple[int, bool]:
        """Add a task. Returns (task_id, created). An existing idempotency key returns that task."""
        now = self.clock.now()
        attempts = max_attempts or self.cfg.for_type(task_type).max_attempts
        with tx(self.conn):
            if idempotency_key is not None:
                row = self.conn.execute(
                    "SELECT id FROM tasks WHERE idempotency_key = ?", (idempotency_key,)
                ).fetchone()
                if row:
                    return row["id"], False
            cur = self.conn.execute(
                "INSERT INTO tasks(type, payload_json, status, attempts, max_attempts, next_run_at, "
                "idempotency_key, created_at, updated_at) VALUES (?, ?, 'pending', 0, ?, ?, ?, ?, ?)",
                (
                    task_type,
                    json.dumps(payload or {}, ensure_ascii=False, sort_keys=True),
                    attempts,
                    iso(now + timedelta(seconds=delay_s)),
                    idempotency_key,
                    iso(now),
                    iso(now),
                ),
            )
            task_id = cur.lastrowid
            record_event(self.conn, self.clock, entity="task", entity_id=str(task_id), kind="created",
                         to_state="pending", data={"type": task_type})
        return task_id, True

    # --- consuming -------------------------------------------------------------------

    def reclaim_expired(self) -> ReclaimResult:
        """Return tasks whose lease expired (their runner died) to pending. This is not counted as
        an attempt, but `reclaims` is: a task that kills its runner `max_reclaims` times (OOM,
        timeout) is dead-lettered instead of looping forever."""
        now = iso(self.clock.now())
        returned, dead = 0, []
        with tx(self.conn):
            rows = self.conn.execute(
                "SELECT * FROM tasks WHERE status = 'running' AND lease_until < ?", (now,)
            ).fetchall()
            for row in rows:
                reclaims = row["reclaims"] + 1
                if reclaims >= self.cfg.max_reclaims:
                    error = f"lease expired {reclaims} times: the runner died mid-task (OOM or timeout?)"
                    self.conn.execute(
                        "UPDATE tasks SET status = 'dead', reclaims = ?, last_error = ?, lease_owner = NULL, "
                        "lease_until = NULL, updated_at = ? WHERE id = ?",
                        (reclaims, error, now, row["id"]),
                    )
                    record_event(self.conn, self.clock, entity="task", entity_id=str(row["id"]), kind="transition",
                                 from_state="running", to_state="dead", data={"type": row["type"], "error": error})
                    dead.append(Task.from_row(self.conn.execute(
                        "SELECT * FROM tasks WHERE id = ?", (row["id"],)).fetchone()))
                else:
                    self.conn.execute(
                        "UPDATE tasks SET status = 'pending', reclaims = ?, lease_owner = NULL, lease_until = NULL, "
                        "updated_at = ? WHERE id = ?",
                        (reclaims, now, row["id"]),
                    )
                    returned += 1
        return ReclaimResult(returned, dead)

    def lease_key(self, key: str, owner: str) -> Task | None:
        """Lease one pending task by its idempotency key (a submit handed to the worker that holds the
        filled form, ADR 0035), or None when it is not pending."""
        now = self.clock.now()
        until = iso(now + timedelta(seconds=self.cfg.lease_seconds))
        with tx(self.conn):
            row = self.conn.execute(
                "UPDATE tasks SET status = 'running', lease_owner = ?, lease_until = ?, updated_at = ? "
                "WHERE idempotency_key = ? AND status = 'pending' RETURNING *",
                (owner, until, iso(now), key)).fetchone()
        return Task.from_row(row) if row else None

    def lease(self, owner: str, types: list[str] | None = None, platforms: list[str] | None = None,
              single: list[str] | None = None, single_except: list[str] | None = None) -> Task | None:
        """Atomically take the next due task, or None. `platforms`: only tasks whose payload names one of
        them (a second browser worker takes the ATS forms, the first keeps hh and its logged-in profile).
        `single`: types of which at most one runs at a time (submits: an e-mailed code is matched to the
        one submit waiting for it). `single_except`: platforms exempt from that rule, which neither wait
        nor block (Ashby and Lever mail no code)."""
        now = self.clock.now()
        until = iso(now + timedelta(seconds=self.cfg.lease_seconds))
        type_clause, params = "", []
        if types:
            type_clause = f" AND type IN ({', '.join('?' for _ in types)})"
            params = list(types)
        if platforms:
            type_clause += f" AND json_extract(payload_json, '$.platform') IN ({', '.join('?' for _ in platforms)})"
            params += list(platforms)
        free = list(single_except or []) or ["-"]          # NOT IN () is not SQL: a value no task has
        marks = ", ".join("?" for _ in free)
        for t in single or []:
            type_clause += (f" AND NOT (type = ? AND COALESCE(json_extract(payload_json, '$.platform'), '') "
                            f"NOT IN ({marks}) AND EXISTS (SELECT 1 FROM tasks r WHERE r.status = 'running' "
                            f"AND r.type = ? AND COALESCE(json_extract(r.payload_json, '$.platform'), '') "
                            f"NOT IN ({marks})))")
            params += [t, *free, t, *free]
        with tx(self.conn):
            row = self.conn.execute(
                "UPDATE tasks SET status = 'running', lease_owner = ?, lease_until = ?, updated_at = ? "
                "WHERE id = (SELECT id FROM tasks WHERE status = 'pending' AND next_run_at <= ?"
                # Finishing beats starting: a filled form waiting to be sent goes before a new fill. A search
                # scan (a minute, and the source of new jobs) goes next: behind 150 fills it starved for hours.
                # The hh resume raise and chat read too (short, timed): behind 370 fills the 4-hourly raise
                # waited for hours (2026-12-06).
                f"{type_clause} ORDER BY (type LIKE '%.submit') DESC, (type LIKE 'scan.%' OR type LIKE 'hh.%') DESC, "
                "next_run_at, id "
                "LIMIT 1) RETURNING *",
                (owner, until, iso(now), iso(now), *params),
            ).fetchone()
        return Task.from_row(row) if row else None

    def complete(self, task_id: int) -> None:
        now = iso(self.clock.now())
        with tx(self.conn):
            self.conn.execute(
                "UPDATE tasks SET status = 'done', lease_owner = NULL, lease_until = NULL, last_error = NULL, "
                "attempts = attempts + 1, updated_at = ? WHERE id = ? AND status = 'running'",
                (now, task_id),
            )
            record_event(self.conn, self.clock, entity="task", entity_id=str(task_id), kind="transition",
                         from_state="running", to_state="done")

    def release(self, task_id: int) -> None:
        """Give a leased task back untouched (e.g. the runner is stopping before it started)."""
        now = iso(self.clock.now())
        with tx(self.conn):
            self.conn.execute(
                "UPDATE tasks SET status = 'pending', lease_owner = NULL, lease_until = NULL, updated_at = ? "
                "WHERE id = ? AND status = 'running'",
                (now, task_id),
            )

    def fail(self, task_id: int, error: str, *, permanent: bool = False) -> FailOutcome:
        """Record a failed attempt: reschedule with backoff, or dead-letter."""
        now = self.clock.now()
        error = error[:2000]
        with tx(self.conn):
            row = self.conn.execute("SELECT * FROM tasks WHERE id = ?", (task_id,)).fetchone()
            if row is None:
                raise KeyError(task_id)
            attempts = row["attempts"] + 1
            tcfg = self.cfg.for_type(row["type"])
            if permanent or attempts >= row["max_attempts"]:
                self.conn.execute(
                    "UPDATE tasks SET status = 'dead', attempts = ?, last_error = ?, lease_owner = NULL, "
                    "lease_until = NULL, updated_at = ? WHERE id = ?",
                    (attempts, error, iso(now), task_id),
                )
                record_event(self.conn, self.clock, entity="task", entity_id=str(task_id), kind="transition",
                             from_state="running", to_state="dead",
                             data={"type": row["type"], "attempts": attempts, "error": error[:300]})
                return FailOutcome(dead=True, retry_in_s=None, attempts=attempts)
            delay = backoff_delay(attempts, tcfg.backoff_base_s, tcfg.backoff_cap_s, self.rng)
            self.conn.execute(
                "UPDATE tasks SET status = 'pending', attempts = ?, last_error = ?, next_run_at = ?, "
                "lease_owner = NULL, lease_until = NULL, updated_at = ? WHERE id = ?",
                (attempts, error, iso(now + timedelta(seconds=delay)), iso(now), task_id),
            )
            record_event(self.conn, self.clock, entity="task", entity_id=str(task_id), kind="retry",
                         data={"attempt": attempts, "retry_in_s": round(delay, 1), "error": error[:300]})
        return FailOutcome(dead=False, retry_in_s=delay, attempts=attempts)

    # --- inspection ------------------------------------------------------------------

    def get(self, task_id: int) -> Task | None:
        row = self.conn.execute("SELECT * FROM tasks WHERE id = ?", (task_id,)).fetchone()
        return Task.from_row(row) if row else None

    def counts(self) -> dict[str, int]:
        rows = self.conn.execute("SELECT status, COUNT(*) AS n FROM tasks GROUP BY status").fetchall()
        return {r["status"]: r["n"] for r in rows}

    def due_count(self) -> int:
        now = iso(self.clock.now())
        return self.conn.execute(
            "SELECT COUNT(*) FROM tasks WHERE status = 'pending' AND next_run_at <= ?", (now,)
        ).fetchone()[0]

    def dead(self, limit: int = 10) -> list[Task]:
        """The newest dead-letter tasks. Not the ones replaced on purpose by a newer scan or fill (SUPERSEDED): they
        are a normal end, 47 of 88 in /status on 2026-12-13."""
        rows = self.conn.execute(
            "SELECT * FROM tasks WHERE status = 'dead' AND COALESCE(last_error, '') NOT LIKE ? "
            "ORDER BY updated_at DESC LIMIT ?", (SUPERSEDED, limit)
        ).fetchall()
        return [Task.from_row(r) for r in rows]
