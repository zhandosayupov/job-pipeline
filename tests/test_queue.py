import random

import pytest

from jobpipe.clock import parse_iso
from jobpipe.services.queue import Queue, backoff_delay


@pytest.fixture
def q(conn, clock, queue_cfg, rng):
    return Queue(conn, clock, queue_cfg, rng)


def test_backoff_bounds_and_growth():
    rng = random.Random(1)
    for attempt in range(1, 10):
        d = min(100, 10 * 2 ** (attempt - 1))
        for _ in range(50):
            v = backoff_delay(attempt, 10, 100, rng)
            assert d / 2 <= v <= d
    with pytest.raises(ValueError):
        backoff_delay(0, 10, 100, rng)


def test_enqueue_idempotent(q):
    a, created_a = q.enqueue("x", {"n": 1}, idempotency_key="k1")
    b, created_b = q.enqueue("x", {"n": 2}, idempotency_key="k1")
    assert a == b and created_a and not created_b
    assert q.get(a).payload == {"n": 1}


def test_lease_respects_due_time_and_order(q, clock):
    later, _ = q.enqueue("x", delay_s=30)
    first, _ = q.enqueue("x")
    second, _ = q.enqueue("x")
    assert q.lease("w").id == first
    assert q.lease("w").id == second
    assert q.lease("w") is None
    clock.advance(31)
    assert q.lease("w").id == later


def test_lease_filters_types(q):
    q.enqueue("a")
    b, _ = q.enqueue("b")
    assert q.lease("w", types=["b"]).id == b
    assert q.lease("w", types=["b"]) is None


def test_fail_retries_with_backoff_then_dead(q, clock):
    tid, _ = q.enqueue("x")  # max_attempts 3, base 10
    t = q.lease("w")
    out = q.fail(t.id, "boom")
    assert not out.dead and 5 <= out.retry_in_s <= 10
    task = q.get(tid)
    assert task.status == "pending" and task.attempts == 1 and task.last_error == "boom"
    assert q.lease("w") is None  # not due yet
    clock.advance(out.retry_in_s + 0.001)
    q.fail(q.lease("w").id, "boom2")
    clock.advance(100)
    out = q.fail(q.lease("w").id, "boom3")
    assert out.dead
    assert q.get(tid).status == "dead"
    assert q.counts() == {"dead": 1}
    kinds = [r[0] for r in q.conn.execute("SELECT kind FROM events WHERE entity='task' ORDER BY id")]
    assert kinds == ["created", "retry", "retry", "transition"]


def test_permanent_failure_dead_letters_at_once(q):
    tid, _ = q.enqueue("x")
    assert q.fail(q.lease("w").id, "bad input", permanent=True).dead
    assert q.get(tid).attempts == 1


def test_expired_lease_is_reclaimed_without_counting_attempt(q, clock, queue_cfg):
    tid, _ = q.enqueue("x")
    q.lease("dead-runner")
    assert q.reclaim_expired().returned == 0
    clock.advance(queue_cfg.lease_seconds + 1)
    assert q.reclaim_expired().returned == 1
    t = q.get(tid)
    assert t.status == "pending" and t.attempts == 0


def test_poison_pill_dead_letters_after_max_reclaims(q, clock, queue_cfg):
    """A task that kills its runner every time (OOM, timeout) must not loop forever."""
    tid, _ = q.enqueue("x")
    for i in range(queue_cfg.max_reclaims):
        assert q.lease("runner").id == tid
        clock.advance(queue_cfg.lease_seconds + 1)
        res = q.reclaim_expired()
        if i < queue_cfg.max_reclaims - 1:
            assert res.returned == 1 and not res.dead
    assert [t.id for t in res.dead] == [tid]
    assert q.get(tid).status == "dead" and "lease expired" in q.get(tid).last_error


def test_complete_and_release(q):
    a, _ = q.enqueue("x")
    b, _ = q.enqueue("x")
    q.complete(q.lease("w").id)
    q.release(q.lease("w").id)
    assert q.get(a).status == "done"
    assert q.get(b).status == "pending"


def test_next_run_at_is_iso_utc(q):
    tid, _ = q.enqueue("x", delay_s=60)
    assert parse_iso(q.get(tid).next_run_at).tzinfo is not None


def test_submit_tasks_go_before_new_fills(conn, clock, queue_cfg):
    from jobpipe.services.queue import Queue

    q = Queue(conn, clock, queue_cfg)
    q.enqueue("apply.fill", {"n": 1}, idempotency_key="f1")
    clock.advance(1)
    q.enqueue("apply.submit", {"n": 2}, idempotency_key="s1")
    assert q.lease("w", ["apply.fill", "apply.submit"]).type == "apply.submit"


def test_worker_scan_goes_before_older_fills(app_cfg, clock):
    from jobpipe.adapters.storage.db import open_db
    from jobpipe.services.queue import Queue

    conn = open_db(app_cfg.paths.db_path, clock)
    q = Queue(conn, clock, app_cfg.settings.queue)
    q.enqueue("apply.fill", {"app_id": "a"}, idempotency_key="f1")
    clock.advance(60)
    q.enqueue("scan.web", {"source": "hh"}, idempotency_key="s1")
    clock.advance(1)
    assert q.lease("worker:x", ["apply.fill", "apply.submit", "scan.web"]).type == "scan.web"


def test_a_worker_can_take_only_its_platforms(app_cfg, clock):
    from jobpipe.adapters.storage.db import open_db
    from jobpipe.services.queue import Queue

    conn = open_db(app_cfg.paths.db_path, clock)
    q = Queue(conn, clock, app_cfg.settings.queue)
    q.enqueue("apply.fill", {"app_id": "a", "platform": "hh"}, idempotency_key="f1")
    q.enqueue("scan.web", {"source": "hh", "platform": "hh"}, idempotency_key="s1")
    q.enqueue("apply.fill", {"app_id": "b", "platform": "greenhouse"}, idempotency_key="f2")
    clock.advance(1)
    t = q.lease("worker:laptop-2", ["apply.fill", "scan.web"], ["greenhouse", "lever", "ashby", "generic"])
    assert t.payload["app_id"] == "b"
    assert q.lease("worker:laptop-2", ["apply.fill", "scan.web"], ["greenhouse"]) is None   # hh is not its
    assert q.lease("worker:laptop", ["apply.fill", "scan.web"]).type == "scan.web"         # the first takes all


def test_lease_single_type_runs_one_at_a_time(q):
    a, _ = q.enqueue("apply.submit")
    b, _ = q.enqueue("apply.submit")
    f, _ = q.enqueue("apply.fill")
    assert q.lease("w1", single=["apply.submit"]).id == a
    assert q.lease("w2", single=["apply.submit"]).id == f      # the second submit waits
    assert q.lease("w2", single=["apply.submit"]) is None
    q.complete(a)
    assert q.lease("w2", single=["apply.submit"]).id == b


def test_lease_single_exempts_platforms_without_a_mailed_code(q):
    g1, _ = q.enqueue("apply.submit", {"platform": "greenhouse"})
    g2, _ = q.enqueue("apply.submit", {"platform": "greenhouse"})
    a1, _ = q.enqueue("apply.submit", {"platform": "ashby"})
    lv, _ = q.enqueue("apply.submit", {"platform": "lever"})
    lease = lambda: q.lease("w", single=["apply.submit"], single_except=["ashby", "lever"])  # noqa: E731
    assert lease().id == g1
    assert lease().id == a1                  # greenhouse g2 waits; ashby and lever do not
    assert lease().id == lv
    assert lease() is None
    q.complete(g1)
    assert lease().id == g2


def test_hh_raise_is_not_stuck_behind_fills(q, clock):
    for i in range(5):
        q.enqueue("apply.fill", {"n": i})
    clock.advance(60)
    r, _ = q.enqueue("hh.raise")
    assert q.lease("w").id == r
