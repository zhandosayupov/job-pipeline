"""`jobpipe selfcheck` (S6): hourly checks that alert the owner when production breaks.

Each check is ok / failing with a reason. The owner is told once when a check starts failing and
once when it recovers (flags `selfcheck.<name>`), never every hour. When everything passes, an
optional dead-man's-switch URL is pinged (settings `selfcheck.ping_url`, e.g. a healthchecks.io
check): a VM that is down cannot send its own alert, the outside service does.
"""
from __future__ import annotations

import json
import logging
import sqlite3
from dataclasses import dataclass
from datetime import datetime, timedelta
from pathlib import Path

from ..adapters.storage.db import available_migrations, current_version
from ..clock import Clock, iso
from ..config.settings import AppConfig
from ..ports.notifier import Notifier
from . import control

LAST_RUN = "last_run."

log = logging.getLogger(__name__)


@dataclass
class Check:
    name: str
    ok: bool
    detail: str = ""


def touch(conn: sqlite3.Connection, clock: Clock, command: str) -> None:
    """Record that `jobpipe run <command>` finished (no event row: the queue runs every minute)."""
    conn.execute("INSERT INTO control(key, value, updated_at) VALUES (?, ?, ?) ON CONFLICT(key) DO UPDATE "
                 "SET value = excluded.value, updated_at = excluded.updated_at",
                 (LAST_RUN + command, iso(clock.now()), iso(clock.now())))


def _age_h(value: str | None, now: datetime) -> float | None:
    if not value:
        return None
    return (now - datetime.fromisoformat(value.replace("Z", "+00:00"))).total_seconds() / 3600


def gather(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig) -> list[Check]:
    sc = cfg.settings.selfcheck
    now = clock.now()
    out: list[Check] = []

    try:
        conn.execute("INSERT INTO control(key, value, updated_at) VALUES ('selfcheck.write', '1', ?) "
                     "ON CONFLICT(key) DO UPDATE SET updated_at = excluded.updated_at", (iso(now),))
        v, latest = current_version(conn), len(available_migrations())
        out.append(Check("database", v == latest, "" if v == latest else f"schema {v}, code expects {latest}"))
    except sqlite3.Error as e:
        out.append(Check("database", False, f"{type(e).__name__}: {e}"))

    # The laptop worker's tasks wait for the laptop: a backlog there is normal (a stale worker is its own
    # check below). Only the VM's own tasks count as overdue.
    from ..api.worker import WORKER_TYPES

    marks = ", ".join("?" for _ in WORKER_TYPES)
    overdue = conn.execute(f"SELECT COUNT(*) FROM tasks WHERE status = 'pending' AND next_run_at < ? "
                           f"AND type NOT IN ({marks})",
                           (iso(now - timedelta(minutes=sc.task_overdue_min)), *WORKER_TYPES)).fetchone()[0]
    out.append(Check("queue", overdue == 0, f"{overdue} task(s) overdue > {sc.task_overdue_min} min" if overdue
                     else ""))
    # A scan replaced by a newer one is bookkeeping, not a failure.
    # New dead tasks only (a day): old ones were reported already and would keep the check red forever.
    dead = conn.execute("SELECT COUNT(*) FROM tasks WHERE status = 'dead' AND updated_at >= ? "
                        "AND COALESCE(last_error, '') != 'superseded by a newer scan'",
                        (iso(now - timedelta(hours=24)),)).fetchone()[0]
    out.append(Check("dead_tasks", dead == 0, f"{dead} dead task(s) today: jobpipe task list --status dead" if dead
                     else ""))
    # A resume raise whose outcome is unknown (hh_raise) costs nothing to repeat: it must not keep this red.
    unknown = len(control.SideEffects(conn, clock).unknown(exclude_kinds=("hh_raise",)))
    out.append(Check("side_effects", unknown == 0, f"{unknown} unknown outcome(s): jobpipe effects list"
                     if unknown else ""))

    for command, max_h in sc.max_age_hours.items():
        age = _age_h(control.get_flag(conn, LAST_RUN + command), now)
        if age is None:
            continue                       # never ran here: not deployed (yet)
        out.append(Check(f"timer.{command}", age <= max_h,
                         f"last `run {command}` {age:.1f} h ago (limit {max_h} h)" if age > max_h else ""))

    backups = sorted(Path(cfg.paths.data_dir, "backups").glob("jobpipe-*.db"))
    if backups or control.get_flag(conn, LAST_RUN + "backup"):
        if not backups:
            out.append(Check("backup", False, "no backup file"))
        else:
            b = backups[-1]
            age = (now.timestamp() - b.stat().st_mtime) / 3600
            # quick_check reads the whole file (44 s on the VM): once per backup file, then remembered
            seen = control.get_flag(conn, "selfcheck.backup_checked") or ""
            ident = f"{b.name}:{b.stat().st_size}:{int(b.stat().st_mtime)}"
            if seen.startswith(ident + " "):
                good = seen.endswith(" ok")
            else:
                good = _integrity(b)
                control.set_flag(conn, clock, "selfcheck.backup_checked", f"{ident} {'ok' if good else 'bad'}",
                                 actor="selfcheck")
            out.append(Check("backup", age <= 26 and good,
                             "" if age <= 26 and good else f"{b.name}: {age:.0f} h old, integrity {good}"))

    for wid, last in conn.execute("SELECT id, last_seen FROM workers").fetchall():
        age = _age_h(last, now)
        out.append(Check(f"worker.{wid}", age <= sc.worker_stale_hours,
                         f"last heartbeat {age:.1f} h ago" if age > sc.worker_stale_hours else ""))

    for src, finished, status in conn.execute(
            "SELECT s.source, s.finished_at, s.status FROM source_runs s JOIN (SELECT source, MAX(id) id FROM "
            "source_runs GROUP BY source) m ON m.id = s.id").fetchall():
        if src not in cfg.sources.sources or not cfg.sources.sources[src].enabled:
            continue
        age = _age_h(finished, now)
        ok = age is not None and age <= sc.source_stale_hours
        detail = "" if ok else (f"last run never finished ({status})" if age is None
                                else f"last fetched {age:.0f} h ago ({status})")
        out.append(Check(f"source.{src}", ok, detail))
    return out


def _integrity(path: Path) -> bool:
    try:
        c = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
        try:
            return c.execute("PRAGMA quick_check").fetchone()[0] == "ok"
        finally:
            c.close()
    except sqlite3.Error:
        return False


LLM_FLAG = "selfcheck.llm_pings"


def llm_checks(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, router_factory) -> list[Check]:
    """One `ping` a day to every provider that is on and has a key, so a dead key or quota shows before labeling
    fails: the chain hides a dead provider behind the next one. One that did not answer is asked again every hour, and
    is told about after the second time in a row (a 503 passes). When nobody answers, that is the one alert."""
    from .llm_router import LLMUnavailable

    day = clock.now().date().isoformat()
    old = json.loads(control.get_flag(conn, LLM_FLAG) or "{}")
    state = {"day": day, "ok": old.get("ok", []) if old.get("day") == day else [], "fails": dict(old.get("fails", {}))}
    names = [n for n, p in cfg.llm.providers.items() if p.enabled and cfg.secrets.get(p.key_env)]
    state["fails"] = {n: c for n, c in state["fails"].items() if n in names}
    router = router_factory()
    for name in names:
        if name in state["ok"]:
            continue
        try:
            router.complete("ping", {"word": "selfcheck"}, chain=[name])
            state["ok"].append(name)
            state["fails"].pop(name, None)
        except LLMUnavailable as e:
            # skipped: our own quota, cooldown or breaker, which says nothing about the key or the service
            if not all(": skipped (" in a for a in e.attempts):
                state["fails"][name] = state["fails"].get(name, 0) + 1
        except ValueError:          # the prompt or the config: told as a failed ping, the other checks still count
            log.exception("the ping could not be asked")
            state["fails"][name] = state["fails"].get(name, 0) + 1
    state["fails"] = dict(sorted(state["fails"].items()))
    if state != old:
        control.set_flag(conn, clock, LLM_FLAG, json.dumps(state), actor="selfcheck")
    fails = state["fails"]
    if all(n in fails for n in names):
        return [Check("llm", False, "no LLM provider answered the daily ping (see /status)")]
    return [Check("llm", True)] + [
        Check(f"llm.{n}", fails.get(n, 0) < 2, f"{n} did not answer {fails[n]} pings in a row (see /status)"
              if fails.get(n, 0) >= 2 else "") for n in names]


def run(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, notifier: Notifier, ping=None,
        router_factory=None) -> list[Check]:
    checks = gather(conn, clock, cfg)
    if router_factory is not None and cfg.llm.tasks.get("ping"):
        checks += llm_checks(conn, clock, cfg, router_factory)
    names = {c.name for c in checks}
    for (key,) in conn.execute("SELECT key FROM control WHERE key LIKE 'selfcheck.%' AND value = 'fail'").fetchall():
        if key.removeprefix("selfcheck.") not in names:      # the check is gone (source disabled, worker removed)
            control.set_flag(conn, clock, key, "gone", actor="selfcheck")
    for c in checks:
        flag = f"selfcheck.{c.name}"
        was_failing = control.get_flag(conn, flag) == "fail"
        if not c.ok and not was_failing:
            if notifier.send(f"🚨 selfcheck: {c.name} — {c.detail}"):
                control.set_flag(conn, clock, flag, "fail", actor="selfcheck")
        elif c.ok and was_failing:
            notifier.send(f"✅ selfcheck: {c.name} снова в порядке.", silent=True)
            control.set_flag(conn, clock, flag, "ok", actor="selfcheck")
    url = cfg.settings.selfcheck.ping_url
    if url and all(c.ok for c in checks):
        (ping or _ping)(url)
    return checks


def _ping(url: str) -> None:
    import contextlib

    import httpx

    # A failed ping needs no handling: the outside service alerts when pings stop.
    with contextlib.suppress(httpx.HTTPError):
        httpx.get(url, timeout=10)
