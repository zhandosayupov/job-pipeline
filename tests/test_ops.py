"""ADR 0040: the VM starts only the work it has, one heavy job at a time, and the bot has room.

`ops/queue_due.py` is the ExecCondition of the queue unit; the unit files are the other half of the design, so a few
of their promises are pinned here (the apply timer must never wait for a heavy job: the hh raise schedule rides on it).
"""
from __future__ import annotations

import configparser
import importlib.util
import os
import shutil
import subprocess
import sys
from datetime import UTC, datetime
from pathlib import Path

import pytest

from jobpipe.adapters.storage.db import open_db
from jobpipe.api.worker import WORKER_TYPES
from jobpipe.clock import _FMT, SystemClock, iso
from jobpipe.config.settings import QueueCfg, SelfcheckCfg
from jobpipe.services import control
from jobpipe.services.queue import Queue
from jobpipe.services.selfcheck import touch
from jobpipe.workers.handlers import HANDLERS

REPO = Path(__file__).resolve().parents[1]
OPS = REPO / "ops"
UNITS = OPS / "systemd"
HEAVY = ("collect", "tailor", "inbox", "backup", "retention")
LOCK = "/var/lib/jobpipe/heavy.lock"


def _load():
    spec = importlib.util.spec_from_file_location("queue_due", OPS / "queue_due.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


qd = _load()


def _unit(name: str) -> configparser.ConfigParser:
    cp = configparser.ConfigParser(strict=False, interpolation=None)
    cp.optionxform = str
    cp.read(UNITS / f"jobpipe-{name}.service", encoding="utf-8")
    return cp


@pytest.fixture
def q(conn, queue_cfg, clock):
    touch(conn, clock, "queue")                       # the queue ran just now
    return Queue(conn, clock, queue_cfg)


# --- the check -----------------------------------------------------------------------------------------------------


def test_an_idle_vm_has_nothing_for_the_queue_runner(conn, clock, q):
    assert qd.due(conn, clock.now()) is None


def test_a_due_task_the_vm_handles_starts_the_runner_and_a_future_one_does_not(conn, clock, q):
    q.enqueue("question.llm", {"x": 1}, delay_s=120)                # a retry backoff: not due yet
    assert qd.due(conn, clock.now()) is None
    clock.advance(121)
    assert qd.due(conn, clock.now()) == "a task is due"


def test_the_laptop_workers_tasks_are_not_the_runners_business(conn, clock, q):
    for t in ("apply.fill", "apply.submit", "scan.web", "hh.raise", "hh.chats"):
        q.enqueue(t, {"platform": "hh"}, idempotency_key=t)
    assert qd.due(conn, clock.now()) is None                        # without this the 370 fills would start it daily


def test_an_expired_lease_starts_the_runner_whatever_the_type(conn, clock, q):
    q.enqueue("apply.fill", {"platform": "hh"}, idempotency_key="fill-1")
    assert q.lease_key("fill-1", "laptop") is not None              # leased for 60 s (the fixture's lease_seconds)
    assert qd.due(conn, clock.now()) is None
    clock.advance(61)
    assert qd.due(conn, clock.now()) == "a lease expired"


def test_an_unknown_outcome_not_told_yet_starts_the_runner_but_a_resume_look_does_not(conn, clock, q):
    se = control.SideEffects(conn, clock)
    se.plan("hh.raise:2026-11-26T06:00", "hh_raise")
    se.mark("hh.raise:2026-11-26T06:00", "unknown")
    assert qd.due(conn, clock.now()) is None                        # ADR 0040: nobody is told about these
    se.plan("apply:imc:1", "submit")
    se.mark("apply:imc:1", "unknown")
    assert qd.due(conn, clock.now()) == "an unknown outcome is not told yet"
    se.mark_notified(["apply:imc:1"])
    assert qd.due(conn, clock.now()) is None


def test_the_runner_starts_at_least_every_five_minutes_and_at_the_very_first_run(conn, clock, q):
    clock.advance(qd.IDLE_FLOOR_S - 1)
    assert qd.due(conn, clock.now()) is None
    clock.advance(2)
    assert qd.due(conn, clock.now()) == "no run for 5 minutes"
    conn.execute("DELETE FROM control WHERE key = 'last_run.queue'")
    assert qd.due(conn, clock.now()) == "no run for 5 minutes"      # no mark at all: a fresh database


# --- the check agrees with the code it stands in front of -----------------------------------------------------------


def test_the_lists_and_formats_the_check_copies_match_the_project():
    assert set(qd.HANDLED) == set(HANDLERS)                         # a new VM-side handler must be added to the check
    assert not set(qd.HANDLED) & set(WORKER_TYPES)
    assert qd._FMT == _FMT
    assert datetime.strptime(iso(datetime(2026, 1, 2, 3, 4, 5, 678, tzinfo=UTC)), qd._FMT)
    assert SelfcheckCfg().max_age_hours["queue"] * 3600 >= qd.IDLE_FLOOR_S * 2      # the self-check's limit (30 min)


# --- the command the unit runs -------------------------------------------------------------------------------------


def _run_check(home, python=sys.executable):
    return subprocess.run([python, "-I", "-S", str(OPS / "queue_due.py")], capture_output=True, text=True,
                          env={**os.environ, "JOBPIPE_HOME": str(home)}, timeout=60)


@pytest.fixture
def home(tmp_path):
    """A database whose queue ran just now, on the real clock: the check reads the real time."""
    h = tmp_path / "jobpipe-home"
    c = open_db(h / "data" / "jobpipe.db", SystemClock())
    touch(c, SystemClock(), "queue")
    c.close()
    return h


def test_the_check_exits_with_3_when_idle_and_0_when_there_is_work(home):
    r = _run_check(home)
    assert (r.returncode, r.stdout, r.stderr) == (3, "", "")
    c = open_db(home / "data" / "jobpipe.db", SystemClock())
    Queue(c, SystemClock(), QueueCfg()).enqueue("question.llm", {"x": 1})
    c.close()
    r = _run_check(home)
    assert r.returncode == 0 and "a task is due" in r.stdout


def test_a_check_that_cannot_tell_lets_the_queue_run(tmp_path, home):
    missing = _run_check(tmp_path / "nowhere")
    assert missing.returncode == 0 and "cannot tell" in missing.stderr
    (home / "data" / "jobpipe.db").write_bytes(b"this is not a database" * 100)
    broken = _run_check(home)
    assert broken.returncode == 0 and "cannot tell" in broken.stderr


# --- the unit files --------------------------------------------------------------------------------------------------


def _wrapper_command() -> str:
    cond = _unit("queue")["Service"]["ExecCondition"]
    assert cond.startswith("/bin/sh -c '") and cond.endswith("'")
    return cond[len("/bin/sh -c '"):-1].replace("$$", "$")         # systemd turns $$ into $


@pytest.mark.skipif(shutil.which("sh") is None, reason="needs a POSIX shell")
def test_the_unit_condition_skips_only_on_exit_3_and_never_on_a_broken_check(home):
    script = str(OPS / "queue_due.py")
    cmd = _wrapper_command().replace("/opt/jobpipe/.venv/bin/python", sys.executable.replace("\\", "/")
                                     ).replace("/opt/jobpipe/ops/queue_due.py", script.replace("\\", "/"))
    env = {**os.environ, "JOBPIPE_HOME": str(home)}
    idle = subprocess.run(["sh", "-c", cmd], env=env, capture_output=True, text=True, timeout=60)
    assert idle.returncode == 1                                     # systemd: skipped, not failed
    broken = subprocess.run(["sh", "-c", cmd.replace(script.replace("\\", "/"), "/no/such/queue_due.py")],
                            env=env, capture_output=True, text=True, timeout=60)
    assert broken.returncode == 0                                   # the interpreter's own error (2): run the queue
    nopython = subprocess.run(["sh", "-c", cmd.replace(sys.executable.replace("\\", "/"), "/no/such/python")],
                              env=env, capture_output=True, text=True, timeout=60)
    assert nopython.returncode == 0                                 # 127: run the queue


def test_the_queue_unit_starts_its_runner_only_after_the_check():
    svc = _unit("queue")["Service"]
    assert "ops/queue_due.py" in svc["ExecCondition"] and (OPS / "queue_due.py").is_file()
    assert svc["ExecStart"].endswith("jobpipe run queue --max-seconds 240")


@pytest.mark.parametrize("name", HEAVY)
def test_every_heavy_job_takes_the_one_lock_inside_its_sandbox(name):
    svc = _unit(name)["Service"]
    start = svc["ExecStart"].split()
    assert start[0] == "/usr/bin/flock" and LOCK in start
    assert any(LOCK.startswith(p.rstrip("/") + "/") for p in svc["ReadWritePaths"].split())
    assert "jobpipe" in start[start.index(LOCK) + 1]                # the job itself follows the lock


def test_the_frequent_heavy_jobs_skip_a_busy_tick_and_the_daily_ones_wait_their_turn():
    for name in ("tailor", "inbox"):
        start = _unit(name)["Service"]["ExecStart"].split()
        assert "--nonblock" in start and start[start.index("--conflict-exit-code") + 1] == "0"
    for name in ("collect", "backup", "retention"):
        svc = _unit(name)["Service"]
        start = svc["ExecStart"].split()
        wait = int(start[start.index("--timeout") + 1])
        assert 0 < wait < int(svc["TimeoutStartSec"])
    assert "ExecCondition" not in _unit("tailor")["Service"]       # the lock replaced "not while collect is active"


@pytest.mark.parametrize("name", ["apply", "label", "queue", "digest", "selfcheck", "bot"])
def test_the_light_jobs_never_wait_for_a_heavy_one(name):
    """The apply tick asks for the hh resume raise (ADR 0039); the queue answers the owner: neither may sit behind
    a collect that runs for an hour."""
    assert "flock" not in _unit(name)["Service"]["ExecStart"]


def test_the_bot_is_not_squeezed_below_its_working_set():
    cap = _unit("bot")["Service"]["MemoryMax"]
    assert cap.endswith("M") and int(cap[:-1]) >= 330              # ~330 MB resident + swapped (2026-12-13)
