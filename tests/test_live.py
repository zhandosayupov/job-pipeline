"""Companies with a process going on: no cold applications, and answers the same day (ADR 0054)."""
from datetime import date

import yaml

from jobpipe.adapters.notifier.telegram import RecordingNotifier
from jobpipe.bot.app import BotService
from jobpipe.config.settings import ProtectedCfg, ProtectedEntry
from jobpipe.services import cards, control, live
from jobpipe.services import protected as prot
from jobpipe.services.events import create_entity, transition

from .conftest import REPO
from .test_inbox_flow import add_app, env, state  # noqa: F401  (env is a fixture)


def shortlisted(conn, clock, jid, company, score=90):
    create_entity(conn, clock, "job", jid, columns={"source": "greenhouse", "kind": "ats", "company": company,
                                                    "title": "Engineer", "url": f"https://boards.greenhouse.io/{jid}"},
                  data={"label": {"score": score}})
    for s in ("prefiltered", "labeled", "shortlisted"):
        transition(conn, clock, "job", jid, s)


def message(conn, clock, addr, category="invite", *, ts=None, conv_state="draft_ready", web_only=False, name="",
            subject="Interview", channel="gmail"):
    n = conn.execute("SELECT count(*) FROM messages").fetchone()[0]
    cid = f"conv:{n}"
    create_entity(conn, clock, "conversation", cid, columns={"channel": channel},
                  data={"counterpart": addr, "name": name, "subject": subject,
                        "draft": {"category": category, "web_only": web_only}})
    for s in ("triaged", conv_state):
        transition(conn, clock, "conversation", cid, s)
    ts = ts or live.iso(clock.now())
    conn.execute("INSERT INTO messages(id, conversation_id, channel, direction, ext_id, from_addr, subject, ts, body, "
                 "created_at, category) VALUES (?, ?, ?, 'in', ?, ?, ?, ?, '', ?, ?)",
                 (f"m{n}", cid, channel, f"e{n}", addr, subject, ts, ts, category))
    return cid


def test_a_screening_stops_cold_applications_to_that_company(env, app_cfg, clock):  # noqa: F811
    conn, _, _, notifier, _ = env
    app_cfg.policy.auto_approve_min_score = 65
    shortlisted(conn, clock, "greenhouse:beta:7", "Beta Corp")
    assert cards.auto_approve(conn, clock, app_cfg) == (0, 0)           # one application at a time as it was
    shortlisted(conn, clock, "greenhouse:delta:7", "Delta")
    assert cards.auto_approve(conn, clock, app_cfg)[0] == 1
    shortlisted(conn, clock, "greenhouse:delta:8", "Delta")
    assert cards.handle_job_action(conn, clock, app_cfg, "go", conn.execute(
        "SELECT rowid FROM jobs WHERE id = 'greenhouse:delta:8'").fetchone()[0]).startswith("✅")
    delta, _ = add_app(conn, clock, "Delta", "Other")
    assert live.protect_live(conn, clock, app_cfg, notifier) == []       # applied only: nothing is going on yet
    transition(conn, clock, "application", delta, "replied")
    transition(conn, clock, "application", delta, "interview")
    assert live.protect_live(conn, clock, app_cfg, notifier) == ["Delta"]
    entry = prot.load_file(app_cfg.paths.config_dir / "protected.yaml").companies[-1]
    assert (entry.name, entry.reason, entry.until) == ("Delta", "active_process", "2027-01-25")
    assert state(conn, "applications", "app:greenhouse:delta:7") == "withdrawn"
    assert state(conn, "applications", "app:greenhouse:delta:8") == "draft"        # the owner's own tap: he decides
    assert state(conn, "applications", delta) == "interview"
    assert conn.execute("SELECT min(protected) FROM jobs WHERE company = 'Delta'").fetchone()[0] == 1
    assert "Delta" in notifier.messages[-1] and "Снял неотправленных заявок: 1" in notifier.messages[-1]
    assert live.protect_live(conn, clock, app_cfg, notifier) == []       # told once


def test_unprotect_wins_until_the_process_moves_again(env, app_cfg, clock):  # noqa: F811
    conn, apps, _, notifier, _ = env
    path = app_cfg.paths.config_dir / "protected.yaml"
    app = apps["beta"][0]
    transition(conn, clock, "application", app, "replied")
    transition(conn, clock, "application", app, "screening")
    assert live.protect_live(conn, clock, app_cfg, notifier) == ["Beta Corp"]
    clock.advance(60)
    assert prot.unprotect(path, conn, clock, "Beta Corp")
    assert live.protect_live(conn, clock, app_cfg, notifier) == []
    clock.advance(60)
    transition(conn, clock, "application", app, "interview")
    assert live.protect_live(conn, clock, app_cfg, notifier) == ["Beta Corp"]


def test_an_entry_that_ended_is_renewed_not_doubled(env, app_cfg, clock):  # noqa: F811
    conn, apps, _, notifier, _ = env
    path = app_cfg.paths.config_dir / "protected.yaml"
    ended = ProtectedEntry(name="Beta", aliases=["Beta Corp"], until="2026-01-01")
    prot.save_file(path, ProtectedCfg(companies=[ended]))
    transition(conn, clock, "application", apps["beta"][0], "replied")
    transition(conn, clock, "application", apps["beta"][0], "screening")
    assert live.protect_live(conn, clock, app_cfg, notifier) == ["Beta Corp"]
    companies = prot.load_file(path).companies
    assert len(companies) == 1 and companies[0].until > "2026-12-01"


def test_an_invitation_from_outside_our_applications_counts_by_the_senders_domain(env, app_cfg, clock):  # noqa: F811
    conn, _, _, notifier, _ = env
    add_app(conn, clock, "Orbita AI", "Engineer")
    add_app(conn, clock, "Linkedin", "Engineer")
    message(conn, clock, "anna@orbita.ai")                                # the process began before the application
    message(conn, clock, "hit-reply@linkedin.com")                       # a platform, not the employer
    message(conn, clock, "hr@gamma.com", "screening_question")           # newsletters look like questions too
    message(conn, clock, "x@unknown.io")
    assert live.protect_live(conn, clock, app_cfg, notifier) == ["Orbita AI"]
    add_app(conn, clock, "Novatek", "Engineer")
    message(conn, clock, "hr@mail.novatek.co.uk")
    assert live.protect_live(conn, clock, app_cfg, notifier) == ["Novatek"]


def test_jobs_of_an_entry_that_ended_are_ordinary_again(env, app_cfg, clock):  # noqa: F811
    conn, _, _, notifier, _ = env
    path = app_cfg.paths.config_dir / "protected.yaml"
    prot.save_file(path, ProtectedCfg(companies=[ProtectedEntry(name="Delta", until="2099-01-01"),
                                                 ProtectedEntry(name="Omega")]))
    shortlisted(conn, clock, "greenhouse:delta:7", "Delta")
    shortlisted(conn, clock, "greenhouse:omega:7", "Omega")
    prot.mark_jobs(conn, prot.ProtectedPool(prot.load_file(path)))

    def marked():
        return [r[0] for r in conn.execute("SELECT company FROM jobs WHERE protected = 1 ORDER BY company")]

    live.protect_live(conn, clock, app_cfg, notifier)
    assert marked() == ["Delta", "Omega"]
    prot.save_file(path, ProtectedCfg(companies=[ProtectedEntry(name="Delta", until="2026-01-01"),
                                                 ProtectedEntry(name="Omega")]))
    live.protect_live(conn, clock, app_cfg, notifier)
    assert marked() == ["Omega"]


def test_unanswered_people_are_listed_once_a_day_in_the_evening(env, app_cfg, clock):  # noqa: F811
    conn, _, _, _, _ = env
    notifier = RecordingNotifier()
    message(conn, clock, "noreply@hh.ru", web_only=True, name="hh", subject="Новое сообщение")
    message(conn, clock, "noreply@hh.ru", web_only=True, name="hh", subject="Вам написали")
    message(conn, clock, "ann@delta.example", name="Ann W", subject="Interview with  Delta")
    message(conn, clock, "hh:Omega", "screening_question", channel="hh", subject="")
    message(conn, clock, "old@x.com", ts="2026-10-01T00:00:00Z")
    done = message(conn, clock, "done@x.com", name="Done")
    transition(conn, clock, "conversation", done, "triaged")
    transition(conn, clock, "conversation", done, "waiting")
    remind = lambda: live.remind_replies(conn, clock, app_cfg, notifier)     # noqa: E731
    assert remind() == 0                                                     # 11:00 in Almaty
    clock.advance(7 * 3600)
    control.set_flag(conn, clock, control.PAUSED, "1")
    assert remind() == 0
    control.set_flag(conn, clock, control.PAUSED, "0")
    assert remind() == 4 and remind() == 0
    [text] = notifier.messages
    lines = text.splitlines()
    assert "4" in lines[0]
    assert {lines[1], lines[2]} == {"• Ann W, приглашение, 26.11: Interview with Delta", "• Omega, вопросы, 26.11"}
    assert lines[3].startswith("• hh, приглашение, 26.11 (писем: 2)")          # people come before no-reply senders
    assert "Старше 14 дней: 1" in text and "Done" not in text
    clock.advance(24 * 3600)
    assert remind() == 4


def test_the_time_of_a_message_may_have_any_shape(env, app_cfg, clock):  # noqa: F811
    conn, _, _, _, _ = env
    notifier = RecordingNotifier()
    clock.advance(7 * 3600)
    for n, ts in enumerate(("2026-11-26T07:00:01Z", "2026-11-26T07:00:01+00:00", "2026-11-26T07:00:01", "2026-11-26?")):
        message(conn, clock, f"p{n}@x.com", ts=ts)
    assert live.remind_replies(conn, clock, app_cfg, notifier) == 4
    assert notifier.messages[0].count(", приглашение, 26.11: ") == 3
    assert ", приглашение: Interview" in notifier.messages[0]


def test_protect_takes_several_names_and_the_example_covers_the_trading_firms(env, app_cfg, clock):  # noqa: F811
    text = BotService(app_cfg, clock).protect("WorldQuant; Point72 ;AQR")
    assert text.count("добавлена") == 3
    cfg = ProtectedCfg.model_validate(yaml.safe_load((REPO / "config.example" / "protected.yaml").read_text("utf-8")))
    pool = prot.ProtectedPool(cfg, date(2026, 12, 23))
    for name in ("WorldQuant LLC", "Point72", "Schonfeld", "AQR", "Stevens Capital Management", "Davinciderivatives"):
        assert pool.match(name), name
