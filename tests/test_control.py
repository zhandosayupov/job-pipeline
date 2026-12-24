import subprocess
import sys
import time

import pytest

from jobpipe.domain.errors import Paused
from jobpipe.services import control


def test_flags_and_events(conn, clock):
    assert not control.is_paused(conn)
    control.set_flag(conn, clock, control.PAUSED, "1")
    control.set_flag(conn, clock, control.PAUSED, "1")  # no-op, no second event
    assert control.is_paused(conn)
    with pytest.raises(Paused):
        control.ensure_not_paused(conn)
    n = conn.execute("SELECT COUNT(*) FROM events WHERE entity = 'control'").fetchone()[0]
    assert n == 1


def test_dry_run_defaults_on(conn, clock):
    assert control.is_dry_run(conn, "hh")
    control.set_flag(conn, clock, "dry_run.hh", "0")
    assert not control.is_dry_run(conn, "hh")
    assert control.is_dry_run(conn, "greenhouse")


def test_side_effect_key_is_reserved_once(conn, clock):
    se = control.SideEffects(conn, clock)
    assert se.plan("apply:x:1", "submit")
    assert not se.plan("apply:x:1", "submit")
    se.mark("apply:x:1", "done")
    assert not se.plan("apply:x:1", "submit")
    assert se.status("apply:x:1") == "done"


def test_side_effect_refused_while_paused(conn, clock):
    control.set_flag(conn, clock, control.PAUSED, "1")
    with pytest.raises(Paused):
        control.SideEffects(conn, clock).plan("k", "submit")


def test_running_side_effect_is_not_orphaned(conn, clock):
    live = control.start_run(conn, clock, "run queue")
    control.SideEffects(conn, clock, run_id=live).plan("k", "submit")
    assert control.SideEffects(conn, clock).orphaned_to_unknown() == []


def test_a_submit_waiting_in_the_queue_is_not_orphaned(conn, clock, app_cfg):
    """The worker API reserves a submit's key (no run) and the one-at-a-time rule makes it wait for minutes. Every
    queue run flipped it to «unknown» and told the owner to check an empty /pending (36 times on 2026-12-12)."""
    from jobpipe.services.queue import Queue

    q = Queue(conn, clock, app_cfg.settings.queue)
    se = control.SideEffects(conn, clock)
    assert se.plan("apply:x:1", "submit", {"app_id": "app:x:1"})
    q.enqueue("apply.submit", {"app_id": "app:x:1"}, idempotency_key="submit:app:x:1:1")
    assert se.orphaned_to_unknown() == [] and se.status("apply:x:1") == "planned"
    task = q.lease("worker:test", ["apply.submit"])                      # running: still not an orphan
    assert se.orphaned_to_unknown() == []
    q.complete(task.id)                                          # gone without a result: the safety net is back
    assert se.orphaned_to_unknown() == ["apply:x:1"] and se.status("apply:x:1") == "unknown"


def test_only_the_waiting_apps_own_submit_is_exempt(conn, clock, app_cfg):
    from jobpipe.services.queue import Queue

    q = Queue(conn, clock, app_cfg.settings.queue)
    q.enqueue("apply.submit", {"app_id": "app:other:1"}, idempotency_key="submit:app:other:1:1")
    se = control.SideEffects(conn, clock)
    se.plan("apply:x:1", "submit", {"app_id": "app:x:1"})                # another app's task does not cover it
    se.plan("tg:draft:1", "tg_draft", {"app_id": "app:other:1"})         # nor does a task cover another kind
    assert sorted(se.orphaned_to_unknown()) == ["apply:x:1", "tg:draft:1"]


def test_planned_effect_of_a_dead_run_still_becomes_unknown(conn, clock):
    run = control.start_run(conn, clock, "run queue")
    control.SideEffects(conn, clock, run_id=run).plan("apply:y:1", "submit", {"app_id": "app:y:1"})
    control.finish_run(conn, clock, run, "failed", {})
    assert control.SideEffects(conn, clock).orphaned_to_unknown() == ["apply:y:1"]


def test_reap_stale_runs(conn, clock):
    control.start_run(conn, clock, "run queue", pid=999999)
    assert control.reap_stale_runs(conn, clock) == 1
    assert conn.execute("SELECT status FROM runs").fetchone()[0] == "failed"


def test_stop_running_terminates_a_real_process_within_grace(conn, clock):
    """S0 done-condition: /pause stops a running job in <= 10 s."""
    proc = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
    try:
        run_id = control.start_run(conn, clock, "run queue", pid=proc.pid)
        t0 = time.monotonic()
        report = control.stop_running(conn, clock, grace_s=8)
        proc.wait(timeout=10)
        assert time.monotonic() - t0 < 10
        assert proc.pid in report.terminated
        status = conn.execute("SELECT status FROM runs WHERE id = ?", (run_id,)).fetchone()[0]
        assert status == "killed"
    finally:
        if proc.poll() is None:
            proc.kill()


def test_a_process_that_is_not_ours_does_not_stop_the_kill_switch(conn, clock, monkeypatch):
    ids = [control.start_run(conn, clock, f"run {i}", pid=pid) for i, pid in enumerate((111, 222))]
    monkeypatch.setattr(control, "is_same_process", lambda row: True)

    def kill(pid, sig):
        if pid == 111:
            raise PermissionError

    monkeypatch.setattr(control.os, "kill", kill)
    assert control.stop_running(conn, clock, grace_s=0).terminated == [222]
    status = dict(conn.execute("SELECT id, status FROM runs").fetchall())
    assert status == {ids[0]: "running", ids[1]: "killed"}
