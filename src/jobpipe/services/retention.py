"""Retention (ADR 0018): the VM disk and RAM are small, so old detail is deleted or compacted to a
resolution, keeping only what future runs need to recognise things (dedupe, idempotency, funnel).

| what                          | after                       | becomes                                   |
|-------------------------------|-----------------------------|-------------------------------------------|
| done tasks                    | tasks_done_days             | deleted                                   |
| dead tasks                    | tasks_dead_days             | deleted                                   |
| finished runs                 | runs_days                   | deleted                                   |
| llm_calls                     | llm_calls_days              | summed into llm_daily, then deleted       |
| job/task/control/... events   | events_days                 | deleted (application/conversation kept)   |
| finished jobs                 | jobs_compact_days           | row kept, data_json -> keep_fields only   |
| finished applications         | applications_compact_days   | row kept, data_json -> keep_fields only   |
| done/failed side effects      | side_effects_compact_days   | key kept forever, data_json dropped       |

Unknown side effects and jobs/applications in needs_human states are never touched. Dead tasks
are deleted after tasks_dead_days: by then they were alerted and shown in /status for a month.
"""
from __future__ import annotations

import json
import sqlite3
import time
from datetime import timedelta

from ..adapters.storage.db import tx
from ..clock import Clock, iso
from ..config.settings import RetentionCfg
from ..domain import states

KEPT_EVENT_ENTITIES = ("application", "conversation", "side_effect")


BATCH = 200                # rows per write transaction
VACUUM_PAGES = 500         # pages per step of the incremental vacuum (2 MB)
PAUSE_S = 0.05             # between transactions, so that a waiting writer gets its turn


def _compact(data_json: str, keep: list[str], resolution: str) -> str:
    try:
        data = json.loads(data_json)
    except ValueError:
        data = {}
    out = {k: data[k] for k in keep if k in data}
    out["resolution"] = resolution
    out["compacted"] = True
    return json.dumps(out, ensure_ascii=False, sort_keys=True)


def run_retention(
    conn: sqlite3.Connection, clock: Clock, cfg: RetentionCfg, *, dry_run: bool = False
) -> dict[str, int]:
    """Apply the policy in short transactions (ADR 0048). The rows are looked up first, with no lock held, and written
    in batches; each write repeats the condition, so a row that changed in between is left alone. It used to be one
    transaction: the scan of `jobs` alone reads for over a minute on the VM, every other writer gives up after 30 s,
    and each night brought «database is locked» at 04:00. A run cut short is finished by the next one. With dry_run
    the rows are only counted."""
    now = clock.now()

    def cutoff(days: int) -> str:
        return iso(now - timedelta(days=days))

    def delete(table: str, key: str, where: str, *params) -> int:
        return _in_batches(conn, table, key, where, params, f"DELETE FROM {table}", dry_run)

    def update(table: str, key: str, change: str, where: str, *params) -> int:
        return _in_batches(conn, table, key, where, params, f"UPDATE {table} SET {change}", dry_run)

    counts: dict[str, int] = {}
    counts["tasks_done"] = delete("tasks", "id", "status = 'done' AND updated_at < ?", cutoff(cfg.tasks_done_days))
    counts["tasks_dead"] = delete("tasks", "id", "status = 'dead' AND updated_at < ?", cutoff(cfg.tasks_dead_days))
    counts["runs"] = delete("runs", "id", "status != 'running' AND started_at < ?", cutoff(cfg.runs_days))
    counts["llm_calls"] = _roll_up_llm_calls(conn, cutoff(cfg.llm_calls_days), dry_run)
    marks = ", ".join("?" for _ in KEPT_EVENT_ENTITIES)
    counts["events"] = delete("events", "id", f"ts < ? AND entity NOT IN ({marks})",
                              cutoff(cfg.events_days), *KEPT_EVENT_ENTITIES)
    counts["jobs_compacted"] = _compact_table(
        conn, "jobs", states.states_tagged("job", states.Attention.NOT_OK),
        cutoff(cfg.jobs_compact_days), cfg.keep_fields.get("job", []), dry_run)
    counts["applications_compacted"] = _compact_table(
        conn, "applications", frozenset(states.terminal_states(states.APPLICATION)),
        cutoff(cfg.applications_compact_days), cfg.keep_fields.get("application", []), dry_run)
    # Rows with nothing active (no running cooldown or breaker, no failure streak) carry no
    # information; this also removes keys left over when a provider gained a models list.
    counts["provider_state"] = delete(
        "provider_state", "provider", "consecutive_failures = 0 AND (cooldown_until IS NULL OR cooldown_until < ?) "
        "AND (breaker_until IS NULL OR breaker_until < ?)", iso(now), iso(now))
    counts["side_effects_compacted"] = update(
        "side_effects", "key", "data_json = '{}'", "status IN ('done', 'failed') AND updated_at < ? "
        "AND data_json != '{}'", cutoff(cfg.side_effects_compact_days))
    # S5: recruiter mail keeps its headers, category and triage, but the body and links go
    # once the conversation is idle this long (the funnel needs the category, not the text).
    counts["messages_compacted"] = update(
        "messages", "id", "body = '', data_json = json_remove(data_json, '$.links')",
        "ts < ? AND body != '' AND processed_at IS NOT NULL", cutoff(cfg.messages_compact_days))
    if dry_run:
        return counts
    left = conn.execute("PRAGMA freelist_count").fetchone()[0]
    while left:                                             # each step is a short write of its own
        conn.execute(f"PRAGMA incremental_vacuum({VACUUM_PAGES})").fetchall()
        before, left = left, conn.execute("PRAGMA freelist_count").fetchone()[0]
        if left >= before:                                  # not an auto_vacuum file: nothing to give back
            break
        time.sleep(PAUSE_S)
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchall()
    return counts


def _batches(conn: sqlite3.Connection, table: str, key: str, where: str, params: tuple) -> list[list]:
    ids = [r[0] for r in conn.execute(f"SELECT {key} FROM {table} WHERE {where}", params)]
    return [ids[i: i + BATCH] for i in range(0, len(ids), BATCH)]


def _in_batches(conn: sqlite3.Connection, table: str, key: str, where: str, params: tuple, verb: str,
                dry_run: bool) -> int:
    n = 0
    for ids in _batches(conn, table, key, where, params):
        if dry_run:
            n += len(ids)
            continue
        marks = ", ".join("?" for _ in ids)
        with tx(conn):
            n += conn.execute(f"{verb} WHERE {key} IN ({marks}) AND ({where})", (*ids, *params)).rowcount
        time.sleep(PAUSE_S)
    return n


def _roll_up_llm_calls(conn: sqlite3.Connection, before: str, dry_run: bool) -> int:
    """Summed into llm_daily and deleted in one transaction: apart, a crash would count a day twice. A night's worth
    is small; the look before it keeps the lock untaken when there is nothing to do."""
    n = conn.execute("SELECT COUNT(*) FROM llm_calls WHERE ts < ?", (before,)).fetchone()[0]
    if dry_run or not n:
        return n
    with tx(conn):
        conn.execute(
            "INSERT INTO llm_daily(day, provider, task, calls, ok, tokens_in, tokens_out, cost_usd) "
            "SELECT substr(ts, 1, 10), provider, task, COUNT(*), SUM(status = 'ok'), SUM(tokens_in), "
            "SUM(tokens_out), SUM(cost_usd) FROM llm_calls WHERE ts < ? GROUP BY 1, 2, 3 "
            "ON CONFLICT(day, provider, task) DO UPDATE SET calls = calls + excluded.calls, "
            "ok = ok + excluded.ok, tokens_in = tokens_in + excluded.tokens_in, "
            "tokens_out = tokens_out + excluded.tokens_out, cost_usd = cost_usd + excluded.cost_usd", (before,))
        return conn.execute("DELETE FROM llm_calls WHERE ts < ?", (before,)).rowcount


def _compact_table(conn: sqlite3.Connection, table: str, final_states: frozenset[str], before: str,
                   keep: list[str], dry_run: bool) -> int:
    where = (f"state IN ({', '.join('?' for _ in final_states)}) AND updated_at < ? "
             "AND json_extract(data_json, '$.compacted') IS NOT 1")
    params = (*sorted(final_states), before)
    n = 0
    for ids in _batches(conn, table, "id", where, params):
        if dry_run:
            n += len(ids)
            continue
        with tx(conn):
            rows = conn.execute(
                f"SELECT id, state, data_json FROM {table} WHERE id IN ({', '.join('?' for _ in ids)}) AND ({where})",
                (*ids, *params)).fetchall()
            conn.executemany(f"UPDATE {table} SET data_json = ? WHERE id = ?",
                             [(_compact(r["data_json"], keep, r["state"]), r["id"]) for r in rows])
        n += len(rows)
        time.sleep(PAUSE_S)
    return n


def prune_screenshots(data_dir, clock: Clock, days: int, *, dry_run: bool = False) -> int:
    """Form screenshots older than `days` are deleted from disk (895 MB on the VM on 2026-12-06). The
    ones sent to the owner stay in Telegram; the paths in application data simply stop resolving."""
    from pathlib import Path

    cut = clock.now().timestamp() - days * 86400
    n = 0
    for png in Path(data_dir, "artifacts").glob("*/*.png"):
        try:
            if png.stat().st_mtime < cut:
                if not dry_run:
                    png.unlink()
                n += 1
        except OSError:
            continue
    return n
