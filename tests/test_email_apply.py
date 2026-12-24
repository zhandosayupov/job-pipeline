"""Hacker News applications: a link or an e-mail, and the one message that goes out (ADR 0047)."""
import json
from types import SimpleNamespace

import pytest

from jobpipe.adapters.notifier.telegram import RecordingNotifier
from jobpipe.adapters.storage.db import open_db
from jobpipe.config.settings import PolicyCfg
from jobpipe.services import app_data, control, email_apply
from jobpipe.services import apply as ap
from jobpipe.services.events import create_entity, transition
from jobpipe.services.hn_apply import apply_target
from jobpipe.services.queue import Queue

ASHBY = 'Acme<p>Apply: <a href="https:&#x2F;&#x2F;jobs.ashbyhq.com&#x2F;acme&#x2F;1">https:&#x2F;&#x2F;jobs...</a>'


@pytest.mark.parametrize(("html", "want"), [
    (ASHBY + "<p>or email jobs@acme.io with your CV", {"apply_url": "https://jobs.ashbyhq.com/acme/1"}),
    ('Acme<p>Apply here: <a href="https://acme.io/careers">x</a>', {"apply_url": "https://acme.io/careers"}),
    ("Acme<p>Send your CV to jobs@acme.io, mention Hacker News.", {"apply_email": "jobs@acme.io",
                                                                    "email_plain": True}),
    ("Acme<p>Email your resume to me at vance [at] blackbird [dot] us", {"apply_email": "vance@blackbird.us",
                                                                         "email_plain": True}),
    ('Acme<p>Email careers@acme.ai with "HN Engineer" and something you built',
     {"apply_email": "careers@acme.ai", "email_plain": False}),
    ("Acme<p>To apply, email jobs@acme.io with:", {"apply_email": "jobs@acme.io", "email_plain": False}),
    ("Acme<p>Questions? Contact: jobs@acme.io", {}),
    ("Acme<p>Apply to a@acme.io or b@acme.io", {}),
])
def test_how_a_post_wants_the_application(html, want):
    assert apply_target(html) == want


class Smtp:
    def __init__(self, fail=False):
        self.sent, self.fail = [], fail

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        return False

    def send_message(self, m):
        if self.fail:
            raise OSError("connection reset")
        self.sent.append(m)


@pytest.fixture
def mail(app_cfg, clock, tmp_path):
    conn = open_db(app_cfg.paths.db_path, clock)
    app_cfg.policy = PolicyCfg()
    app_cfg.policy.autonomy["apply"] = "L2"
    control.set_flag(conn, clock, "dry_run.email", "0")
    (tmp_path / "cv.pdf").write_bytes(b"%PDF-1.4 fake")
    (tmp_path / "letter.txt").write_text("I would like to join Acme.", encoding="utf-8")

    def add(n, plain=True, address="jobs@acme.io"):
        jid, app = f"hn:{n}", f"app:hn:{n}"
        create_entity(conn, clock, "job", jid, columns={
            "source": "hn", "kind": "community", "company": f"Acme {n}", "title": "C++ Engineer",
            "url": f"https://news.ycombinator.com/item?id={n}"},
            data={"extra": {"apply_email": address, "email_plain": plain}})
        for s in ("prefiltered", "labeled", "shortlisted"):
            transition(conn, clock, "job", jid, s)
        create_entity(conn, clock, "application", app, columns={"job_id": jid, "idempotency_key": f"apply:{app}"})
        for s in ("tailoring", "ready"):
            transition(conn, clock, "application", app, s)
        data = app_data.load(conn, app)
        data.approved_cv = True
        data.artifacts = {"pdf": str(tmp_path / "cv.pdf"), "letter": str(tmp_path / "letter.txt")}
        app_data.save(conn, app, data)
        return app

    queue, notifier = Queue(conn, clock, app_cfg.settings.queue), RecordingNotifier()
    kb = SimpleNamespace(profile=SimpleNamespace(name="Test Person", email="me@example.com", phone=None, links={}))

    def run(smtp, app):
        return email_apply.send(conn, clock, kb, notifier, lambda: smtp, control.SideEffects(conn, clock), app,
                                "me@example.com", lambda: control.ensure_not_paused(conn))

    def state(app):
        return conn.execute("SELECT state FROM applications WHERE id = ?", (app,)).fetchone()[0]

    def schedule():
        return ap.schedule(conn, clock, app_cfg, queue, notifier)

    return SimpleNamespace(conn=conn, clock=clock, add=add, run=run, state=state, schedule=schedule,
                           notifier=notifier)


def _tasks(conn):
    return [(r["type"], json.loads(r["payload_json"])["app_id"])
            for r in conn.execute("SELECT type, payload_json FROM tasks")]


def test_a_plain_post_gets_one_letter_with_the_cv(mail):
    app = mail.add(1)
    mail.schedule()
    assert mail.state(app) == "submitting" and _tasks(mail.conn) == [("apply.email", app)]
    assert control.SideEffects(mail.conn, mail.clock).orphaned_to_unknown() == []   # waiting, not lost
    smtp = Smtp()
    assert mail.run(smtp, app) == "applied" and mail.state(app) == "applied"
    assert mail.run(smtp, app) == "skipped" and len(smtp.sent) == 1                 # never twice
    m = smtp.sent[0]
    assert m["To"] == "jobs@acme.io" and "Hacker News" in m["Subject"]
    assert [a.get_content_type() for a in m.iter_attachments()] == ["application/pdf"]
    assert "I would like to join Acme." in m.get_body(("plain",)).get_content()


def test_a_post_that_asks_for_more_waits_for_the_owner(mail):
    app = mail.add(2, plain=False)
    mail.schedule()
    assert mail.state(app) == "awaiting_approval" and _tasks(mail.conn) == []
    assert "jobs@acme.io" in mail.notifier.messages[-1]


def test_the_same_address_is_written_to_once_and_a_lost_send_is_not_repeated(mail):
    a, b = mail.add(3), mail.add(4)
    mail.schedule()
    assert mail.run(Smtp(fail=True), a) == "unknown" and mail.state(a) == "submit_unknown"
    other = Smtp()
    assert mail.run(other, b) == "failed" and other.sent == [] and mail.state(b) == "apply_failed"


def test_dry_run_sends_nothing_and_says_how_to_switch_it_on(mail):
    control.set_flag(mail.conn, mail.clock, "dry_run.email", "1")
    app = mail.add(5)
    mail.schedule()
    assert mail.state(app) == "ready" and _tasks(mail.conn) == []
    assert "/dryrun email off" in mail.notifier.messages[-1]
