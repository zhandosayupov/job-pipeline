"""Hard gates (required years, seniority, legal), `jobs regate` and `jobpipe funnel`."""
import json

import pytest

from jobpipe.adapters.storage.db import open_db
from jobpipe.clock import iso
from jobpipe.config.settings import FiltersCfg
from jobpipe.domain.job import Posting
from jobpipe.services import funnel, label
from jobpipe.services import text as T
from jobpipe.services.events import create_entity
from jobpipe.services.prefilter import decide
from jobpipe.services.prompts import PromptStore

from .conftest import REPO
from .test_label import FakeRouter, mk_label, seed, states


@pytest.mark.parametrize("text,years", [
    ("We need 5+ years of experience with C++.", 5),
    ("At least three years of professional software development.", 3),
    ("3-5 years experience in backend development", 3),
    ("Minimum of 7 years in software engineering", 7),
    ("5+ years of C++ and 2+ years of Rust experience", 5),
    ("Experience: 6+ years", 6),
    ("You have 2+ years’ experience building distributed systems", 2),
    ("10+ years of industry experience", 10),
    ("15+ years in business, 4+ years with Kafka required", 4),
    ("5 plus years of experience in C++", 5),
    ("Over 6 years of professional C++ experience", 6),
    ("More than 4 years of hands-on backend work", 4),
    ("Опыт коммерческой разработки от 3 лет", 3),
    ("Опыт работы от 5-х лет на C++", 5),
    ("не менее 4 лет опыта разработки", 4),
    # not a requirement
    ("Founded 12 years ago, we are a 10-year-old company.", None),
    ("Nice to have: 8+ years of experience", None),
    ("9+ years of experience is a plus", None),
    ("Founded over 15 years ago, we build trading systems.", None),
    ("We have more than 10 years in the market.", None),
    ("With over 20 years of history, Acme is a leader.", None),
    ("For more than 12 years we have served clients worldwide.", None),
    ("We offer 25 days of vacation and 401k after 1 year.", None),
    ("Great team, free lunch.", None),
    ("", None),
])
def test_required_years(text, years):
    assert T.required_years(text) == years


def _job(**kw):
    base = dict(source="t", kind="ats", source_job_id="1", company="Acme", title="C++ Engineer",
                url="https://x/1", location="Amsterdam", country="NL",
                description="Low latency C++. Visa sponsorship available.")
    base.update(kw)
    return Posting(**base)


@pytest.mark.parametrize("posting,max_years,rule", [
    (_job(description="6+ years of experience in C++. Visa sponsorship available."), 4, "too_many_years"),
    (_job(description="4+ years of experience in C++."), 4, None),
    (_job(description="6+ years of experience in C++."), None, None),          # gate off by default
    (_job(description="No years named."), 4, None),
    (_job(title="Quant Developer", description="6+ years of experience in C++."), 4, None),   # exception
])
def test_prefilter_years_gate(posting, max_years, rule):
    f = FiltersCfg(title_include=["engineer", "developer"], max_required_years=max_years,
                   years_exceptions=["re:\\bquant"])
    d = decide(posting, f, ["KZ"])
    assert d.rule == rule and d.keep == (rule is None)
    assert "req_years" in d.signals


def ml(jid, lvl="mid", track="backend", visa=True):
    """A label with a seniority and track; visa=True quotes the seeded sponsorship sentence (legal 22)."""
    extra = {"visa": "explicit", "visa_evidence": "Visa sponsorship available"} if visa else {}
    lab = mk_label(jid, **extra)
    return lab.model_copy(update={"level": lvl, "track": track})


@pytest.fixture
def env(app_cfg, clock):
    conn = open_db(app_cfg.paths.db_path, clock)
    from jobpipe.adapters.notifier.telegram import RecordingNotifier
    return conn, app_cfg, RecordingNotifier()


def test_label_gates_skip_senior_outside_tracks_and_low_legal(env, clock):
    conn, cfg, notifier = env
    cfg.settings.label.senior_tracks = ["hft"]
    cfg.settings.label.min_legal = 9
    seed(conn, clock, n=4, protected_ids=("t:3",))

    def rule(item):
        n = item["title"][-1]
        if n == "0":                       # senior, but HFT: kept
            return ml(item["id"], "senior", "hft")
        if n == "1":                       # senior backend: gated
            return ml(item["id"], "senior", "backend")
        return ml(item["id"], visa=False)  # no visa claim: legal capped at unknown 8, gated

    res = label.run(conn, clock, cfg, FakeRouter(rule), notifier)
    st = states(conn)
    lab = lambda jid: json.loads(conn.execute("SELECT data_json FROM jobs WHERE id=?", (jid,)).fetchone()[0])["label"]  # noqa: E731
    assert st["t:1"] == "skipped" and lab("t:1")["gate"] == "level:senior"
    assert st["t:2"] == "skipped" and lab("t:2")["gate"] == "legal:8"
    assert st["t:3"] == "shortlisted"      # protected: always to the owner
    assert st["t:0"] == "shortlisted" and "gate" not in lab("t:0")
    assert res.shortlisted == 2


def test_label_gates_off_by_default(env, clock):
    conn, cfg, notifier = env
    seed(conn, clock, n=1)
    label.run(conn, clock, cfg, FakeRouter(lambda it: ml(it["id"], "senior", "backend")), notifier)
    assert states(conn)["t:0"] == "shortlisted"


def test_label_sends_parsed_years(env, clock):
    conn, cfg, notifier = env
    seed(conn, clock, n=1, req_years=5)
    router = FakeRouter()
    label.run(conn, clock, cfg, router, notifier)
    assert router.calls[0][0]["years"] == 5


def test_regate_moves_old_shortlist(env, clock):
    conn, cfg, notifier = env
    seed(conn, clock, n=3, protected_ids=("t:2",))
    label.run(conn, clock, cfg, FakeRouter(lambda it: ml(it["id"], "senior", "backend")), notifier)
    assert set(states(conn).values()) == {"shortlisted"}
    cfg.settings.label.senior_tracks = ["hft"]
    dry = funnel.regate(conn, clock, cfg, dry_run=True)
    assert (dry.checked, dry.skipped) == (2, 2) and set(states(conn).values()) == {"shortlisted"}
    res = funnel.regate(conn, clock, cfg)
    assert res.reasons == {"level": 2}
    assert states(conn) == {"t:0": "skipped", "t:1": "skipped", "t:2": "shortlisted"}


def test_regate_years_from_stored_description(env, clock):
    conn, cfg, notifier = env
    seed(conn, clock, n=1)
    conn.execute("UPDATE jobs SET data_json = json_set(data_json, '$.description', ?)",
                 ("We need 7+ years of experience in C++.",))
    label.run(conn, clock, cfg, FakeRouter(), notifier)
    cfg.filters.max_required_years = 4
    assert funnel.regate(conn, clock, cfg).reasons == {"years": 1}


def _sent(conn, clock, jid, state, label_data, **cols):
    create_entity(conn, clock, "job", jid, columns={
        "source": "greenhouse", "kind": "ats", "company": jid, "title": "Engineer",
        "country": cols.get("country", "NL"),
        "url": f"https://job-boards.greenhouse.io/{jid}/jobs/1", "posted_at": iso(clock.now())},
        data={"label": label_data, "req_years": cols.get("years")})
    create_entity(conn, clock, "application", f"app:{jid}", columns={"job_id": jid, "idempotency_key": f"k:{jid}"})
    conn.execute("UPDATE applications SET state = ? WHERE id = ?", (state, f"app:{jid}"))
    conn.execute("INSERT INTO events (ts, entity, entity_id, kind, to_state, actor) "
                 "VALUES (?, 'application', ?, 'transition', 'applied', 't')", (iso(clock.now()), f"app:{jid}"))


def test_funnel_groups_answers(env, clock):
    conn, _, _ = env
    mid = {"level": "mid", "track": "hft", "score": 75, "breakdown": {"legal": 25}}
    senior = {"level": "senior", "track": "backend", "score": 55, "breakdown": {"legal": 10}}
    _sent(conn, clock, "a", "interview", mid, years=3)
    _sent(conn, clock, "b", "rejected", mid, years=3)
    _sent(conn, clock, "c", "applied", senior, years=6)
    _sent(conn, clock, "d", "ghosted", senior, years=None)
    out = funnel.funnel(conn)
    assert out["level"]["mid"].sent == 2 and out["level"]["mid"].answered == 1 and out["level"]["mid"].rejected == 1
    assert out["level"]["senior"].silent == 2 and out["level"]["senior"].answered == 0
    assert set(out["years"]) == {"3 y", "5-6 y", "none"}
    assert out["age"]["0-3 d"].sent == 4
    assert out["platform"]["greenhouse"].sent == 4
    text = funnel.render(out)
    assert text.startswith("sent applications: 4") and "senior" in text


def _ack(conn, clock, jid):
    now = iso(clock.now())
    conn.execute("INSERT INTO conversations (id, application_id, channel, state, created_at, updated_at) "
                 "VALUES (?, ?, 'gmail', 'waiting', ?, ?)", (f"c:{jid}", f"app:{jid}", now, now))
    conn.execute("INSERT INTO messages (id, conversation_id, channel, direction, ext_id, ts, category, created_at) "
                 "VALUES (?, ?, 'gmail', 'in', ?, ?, 'ack', ?)", (f"m:{jid}", f"c:{jid}", f"<{jid}>", now, now))


def test_funnel_delivery(env, clock):
    conn, _, _ = env
    mid = {"level": "mid", "track": "hft", "score": 75, "breakdown": {"legal": 25}}
    _sent(conn, clock, "a", "applied", mid)          # an "application received" mail came
    _ack(conn, clock, "a")
    _sent(conn, clock, "b", "rejected", mid)         # a rejection proves it arrived
    _sent(conn, clock, "c", "applied", mid)          # nothing from the company
    _sent(conn, clock, "d", "ghosted", mid)
    _sent(conn, clock, "e", "submit_unknown", mid)   # the submit itself is in doubt: never counted as sent
    out = funnel.funnel(conn)
    assert {k: g.sent for k, g in out["delivery"].items()} == {"confirmed": 2, "unconfirmed": 2}
    assert out["level"]["mid"].sent == 4 and out["level"]["mid"].confirmed == 2
    assert out["level"]["mid"].silent == 3        # an ack is not an answer
    assert funnel.submit_unknown(conn) == 1
    lines = funnel.render(out, unknown=funnel.submit_unknown(conn)).splitlines()
    assert lines[0].startswith("sent applications: 4")
    assert "delivery confirmed: 2 of 4 sent" in lines[1] and lines[2].startswith("submit_unknown: 1")


@pytest.mark.parametrize("state,acked,want", [
    ("applied", True, "confirmed"), ("interview", False, "confirmed"), ("rejected", False, "confirmed"),
    ("applied", False, "unconfirmed"), ("ghosted", False, "unconfirmed"),
])
def test_delivery_bucket(state, acked, want):
    assert funnel.delivery(state, acked) == want


def test_v2_prompts_render():
    store = PromptStore(REPO / "prompts")
    _, msgs = store.render("label", "v2", {"profile": "p", "work_authorized": "KZ", "jobs": "[]"})
    assert '"years"' in msgs[-1]["content"] and "about 3 years" in msgs[0]["content"]
    _, msgs = store.render("cover_letter", "v2", {"job": "j", "matches": "m", "gaps": "g", "facts": "f",
                                                  "language": "English"})
    assert "Do not list or mention gaps" in msgs[0]["content"]
