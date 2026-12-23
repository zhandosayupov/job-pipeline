"""Mute mode (ADR 0037): /mute holds the messages and keeps the worker's windows off the screen."""
from __future__ import annotations

from contextlib import closing
from datetime import timedelta

import pytest

from jobpipe.adapters.notifier.telegram import RecordingNotifier
from jobpipe.adapters.storage.db import connect, open_db
from jobpipe.bot.app import BotService
from jobpipe.config.settings import Secrets
from jobpipe.services import control, dashboard, digest, mute
from jobpipe.services.mute import QuietNotifier

TZ = "Asia/Almaty"          # UTC+5: the fixture clock 06:00 UTC is 11:00 there


class Refusing(RecordingNotifier):
    """Telegram does not take the message."""

    def send(self, text, *, silent=False, buttons=None):
        return False


@pytest.fixture
def quiet(tmp_path, clock):
    """(conn, QuietNotifier over a recording notifier, the recorder) on one database file."""
    path = tmp_path / "quiet.db"
    conn = open_db(path, clock)
    inner = RecordingNotifier()
    yield conn, QuietNotifier(inner, path, clock, TZ), inner
    conn.close()


# --- how long the quiet lasts -------------------------------------------------------------------


@pytest.mark.parametrize("arg, minutes", [
    ("", 120), ("30m", 30), ("2h", 120), ("1.5ч", 90), ("1,5 часа", 90), ("45 мин", 45), ("90min", 90),
    ("1d", 24 * 60), ("3д", 24 * 60),                       # never longer than a day
    ("до 18:00", 7 * 60), ("until 18:00", 7 * 60), ("18:00", 7 * 60),     # 18:00 Almaty = 13:00 UTC, 7 h from 06:00
    ("до 10:00", 23 * 60),                                  # already past today: tomorrow
])
def test_parse_reads_a_length_or_a_clock_time(clock, arg, minutes):
    assert mute.parse(arg, clock.now(), TZ) - clock.now() == timedelta(minutes=minutes)


@pytest.mark.parametrize("arg", ["abc", "0m", "-5m", "25:00", "до 18:61", "2 weeks", "h"])
def test_parse_refuses_what_it_does_not_understand(clock, arg):
    with pytest.raises(ValueError):
        mute.parse(arg, clock.now(), TZ)


def test_span_is_said_the_way_the_owner_counts():
    said = [mute.span(timedelta(minutes=m)) for m in (1, 45, 60, 90, 120)]
    assert said == ["1 мин", "45 мин", "1 ч", "1 ч 30 мин", "2 ч"]


# --- the flag -----------------------------------------------------------------------------------


def test_the_quiet_is_on_until_its_end_and_not_after(conn, clock):
    assert not mute.is_muted(conn, clock) and mute.status_line(conn, clock, TZ) is None
    mute.start(conn, clock, clock.now() + timedelta(hours=2))
    assert mute.is_muted(conn, clock)
    assert mute.status_line(conn, clock, TZ) == "🔕 Тишина до 13:00 (/unmute)"
    clock.advance(2 * 3600 + 1)
    assert not mute.is_muted(conn, clock)                   # over by itself, nothing has to switch it off


def test_unmute_and_a_broken_flag_both_mean_no_quiet(conn, clock):
    mute.start(conn, clock, clock.now() + timedelta(hours=1))
    mute.stop(conn, clock)
    assert not mute.is_muted(conn, clock)
    control.set_flag(conn, clock, mute.MUTE_UNTIL, "tomorrow-ish")
    assert not mute.is_muted(conn, clock)                   # unreadable: never a quiet nobody can end


# --- holding and the digest ---------------------------------------------------------------------


def test_the_same_text_is_counted_not_stored_again(conn, clock):
    for _ in range(3):
        mute.hold(conn, clock, "🧩 captcha: https://x/1")
    mute.hold(conn, clock, "card\nsecond line", buttons=True)
    assert conn.execute("SELECT count(*) FROM held_messages").fetchone()[0] == 2
    assert mute.held_count(conn) == 4


def test_a_long_quiet_keeps_the_newest_messages_only(conn, clock):
    for i in range(mute.KEEP + 25):
        mute.hold(conn, clock, f"message {i}")
    rows = [r["text"] for r in conn.execute("SELECT text FROM held_messages ORDER BY id")]
    assert len(rows) == mute.KEEP and rows[0] == "message 25" and rows[-1] == f"message {mute.KEEP + 24}"


def test_the_digest_is_one_short_message(conn, clock):
    mute.hold(conn, clock, "🧩 Воркер упёрся в капчу: https://x/1\nокно появится")
    clock.advance(1800)
    mute.hold(conn, clock, "📨 Заявка ждёт тебя: Acme\nещё строка", buttons=True)
    mute.hold(conn, clock, "🧩 Воркер упёрся в капчу: https://x/1\nокно появится")
    clock.advance(1800)
    mute.hold(conn, clock, "x" * 300)
    rows = mute._claim(conn)
    text = mute.digest(rows, TZ)
    lines = text.splitlines()
    assert lines[0] == "🔔 Пока была тишина (11:00–12:00): сообщений 4"
    assert lines[1] == "• 🧩 Воркер упёрся в капчу: https://x/1 (×2)"        # the first line only, repeats counted
    assert lines[2] == "• 🔘 📨 Заявка ждёт тебя: Acme"                        # a card is marked
    assert lines[3] == "• " + "x" * 107 + "…"                                  # a long line is cut
    assert "/pending" in lines[-1] and "окно появится" not in text and "ещё строка" not in text
    assert conn.execute("SELECT count(*) FROM held_messages").fetchone()[0] == 0     # taken out: sent once


def test_a_long_list_is_cut_with_a_count(conn, clock):
    for i in range(mute.DIGEST_LINES + 4):
        mute.hold(conn, clock, f"message {i}")
    text = mute.digest(mute._claim(conn), TZ)
    assert "… и ещё 4" in text and text.count("• ") == mute.DIGEST_LINES


# --- release ------------------------------------------------------------------------------------


def test_nothing_is_released_while_the_quiet_lasts(conn, clock):
    mute.start(conn, clock, clock.now() + timedelta(hours=1))
    mute.hold(conn, clock, "held")
    out = RecordingNotifier()
    assert mute.release(conn, clock, out, TZ) == 0 and out.messages == []
    assert mute.held_count(conn) == 1


def test_the_held_messages_go_out_as_one_digest_when_the_quiet_is_over(conn, clock):
    mute.start(conn, clock, clock.now() + timedelta(hours=1))
    mute.hold(conn, clock, "first")
    mute.hold(conn, clock, "second")
    clock.advance(3601)
    out = RecordingNotifier()
    assert mute.release(conn, clock, out, TZ) == 2
    assert len(out.messages) == 1 and "сообщений 2" in out.messages[0]
    assert mute.release(conn, clock, out, TZ) == 0 and len(out.messages) == 1       # nothing twice


def test_a_digest_telegram_refused_is_kept_for_the_next_try(conn, clock):
    mute.hold(conn, clock, "alert")
    mute.hold(conn, clock, "alert")
    mute.hold(conn, clock, "card", buttons=True)
    assert mute.release(conn, clock, Refusing(), TZ) == 0
    assert mute.held_count(conn) == 3                                               # counts survive the round trip
    out = RecordingNotifier()
    assert mute.release(conn, clock, out, TZ) == 3 and "• alert (×2)" in out.messages[0]


# --- the notifier -------------------------------------------------------------------------------


def test_while_muted_a_message_is_held_and_not_sent(quiet, clock):
    conn, notifier, inner = quiet
    mute.start(conn, clock, clock.now() + timedelta(hours=1))
    assert notifier.send("🧩 captcha", buttons=[[("a", "b")]]) is True
    assert notifier.send_file("shot.png", caption="x") is True
    assert inner.messages == [] and inner.files == []
    assert conn.execute("SELECT text, buttons FROM held_messages").fetchall()[0]["buttons"] == 1


def test_after_the_quiet_the_digest_comes_before_the_next_message(quiet, clock):
    conn, notifier, inner = quiet
    mute.start(conn, clock, clock.now() + timedelta(hours=1))
    notifier.send("held one")
    clock.advance(3601)
    assert notifier.send("fresh") is True
    assert len(inner.messages) == 2 and "Пока была тишина" in inner.messages[0] and inner.messages[1] == "fresh"
    notifier.send_file("a.pdf")
    assert inner.files == [("a.pdf", "")]


def test_without_a_quiet_everything_passes_and_the_dashboard_edits_pass_always(quiet, clock):
    conn, notifier, inner = quiet
    assert notifier.send("plain") is True and inner.messages == ["plain"]
    mute.start(conn, clock, clock.now() + timedelta(hours=1))
    mid = notifier.post("📌 dashboard")                    # silent, edited in place: the pin stays current
    assert notifier.edit(mid, "📌 dashboard 2") and notifier.pin(mid)
    assert inner.posted[mid][0] == "📌 dashboard 2" and inner.pinned == [mid]


def test_a_database_that_cannot_be_read_never_costs_a_message(tmp_path, clock):
    inner = RecordingNotifier()
    notifier = QuietNotifier(inner, tmp_path / "no" / "such" / "dir.db", clock, TZ)
    assert notifier.send("still sent") is True and inner.messages == ["still sent"]
    assert notifier.send_file("a.pdf") is True and inner.files == [("a.pdf", "")]


def test_a_half_built_notifier_does_not_recurse():
    with pytest.raises(AttributeError):
        _ = QuietNotifier.__new__(QuietNotifier).post


# --- the bot ------------------------------------------------------------------------------------


@pytest.fixture
def bot(app_cfg, clock, monkeypatch):
    """A BotService whose Telegram is a recorder."""
    open_db(app_cfg.paths.db_path, clock).close()
    app_cfg.secrets = Secrets({"TELEGRAM_BOT_TOKEN": "t"})
    app_cfg.settings.telegram.owner_id = 7
    out = RecordingNotifier()
    monkeypatch.setattr("jobpipe.adapters.notifier.telegram.TelegramNotifier", lambda token, owner: out)
    refreshed = []
    monkeypatch.setattr(BotService, "refresh_dashboard_soon", lambda self, delay_s=3.0: refreshed.append(1))
    svc = BotService(app_cfg, clock)
    svc.refreshed = refreshed
    return svc, out


def test_mute_sets_the_quiet_and_unmute_sends_what_was_held(bot, app_cfg, clock):
    svc, out = bot
    reply = svc.mute("30m")
    assert "Тишина до 11:30 (30 мин)" in reply and "/unmute" in reply
    with closing(connect(app_cfg.paths.db_path)) as conn:
        assert mute.is_muted(conn, clock)
        mute.hold(conn, clock, "🧩 captcha: https://x/1")
        mute.hold(conn, clock, "📨 card", buttons=True)
    assert "Тишина до 11:30" in svc.status_text()
    out.messages.clear()
    reply = svc.unmute()
    assert "Тишина снята" in reply and "Придержано сообщений: 2" in reply
    assert len(out.messages) == 1 and "• 🧩 captcha: https://x/1" in out.messages[0]
    with closing(connect(app_cfg.paths.db_path)) as conn:
        assert not mute.is_muted(conn, clock) and mute.held_count(conn) == 0
    assert "Тишина: нет" in svc.status_text()


def test_mute_with_a_bad_length_changes_nothing(bot, app_cfg, clock):
    svc, _ = bot
    assert "Не понял срок" in svc.mute("when I say so")
    with closing(connect(app_cfg.paths.db_path)) as conn:
        assert not mute.is_muted(conn, clock)


def test_unmute_without_a_quiet_says_so(bot):
    svc, out = bot
    assert svc.unmute() == "Тишины и не было."
    assert out.messages == []


def test_the_pin_is_refreshed_when_the_quiet_starts_and_when_it_is_lifted(bot):
    svc, _ = bot
    svc.mute("30m")
    assert len(svc.refreshed) == 1
    svc.unmute()                                      # nothing was held: the pin still has to lose its line
    assert len(svc.refreshed) == 2


def test_a_quiet_that_ran_out_releases_its_digest_and_clears_the_flag(bot, app_cfg, clock):
    svc, out = bot
    svc.mute("30m")
    with closing(connect(app_cfg.paths.db_path)) as conn:
        mute.hold(conn, clock, "held while it lasted")
    svc.release_held()
    assert out.messages == []                                 # still quiet: nothing goes out
    clock.advance(31 * 60)
    svc.release_held()
    assert len(out.messages) == 1 and "held while it lasted" in out.messages[0]
    with closing(connect(app_cfg.paths.db_path)) as conn:
        assert control.get_flag(conn, mute.MUTE_UNTIL) == ""
    assert out.posted                                          # the pinned dashboard was refreshed without the line


def test_the_dashboard_and_status_show_the_quiet(conn, clock, app_cfg):
    text, _ = dashboard.build(conn, app_cfg, clock)
    assert "Тишина" not in text
    mute.start(conn, clock, clock.now() + timedelta(hours=2))
    mute.hold(conn, clock, "held")
    text, _ = dashboard.build(conn, app_cfg, clock)
    assert "🔕 Тишина до 13:00, придержано сообщений: 1 (/unmute)" in text


# --- the digest of new jobs is not swallowed by the quiet ---------------------------------------


def test_the_job_digest_waits_for_the_end_of_the_quiet(conn, clock):
    out = RecordingNotifier()
    mute.start(conn, clock, clock.now() + timedelta(hours=1))
    assert digest.send(conn, clock, out, TZ, 10) is None and out.messages == []
    clock.advance(3601)
    assert digest.send(conn, clock, out, TZ, 10) is not None and len(out.messages) == 1


# --- the worker ---------------------------------------------------------------------------------


def test_the_heartbeat_carries_the_quiet_to_the_worker(app_cfg, clock):
    from jobpipe.api.worker import WorkerAPI

    conn = open_db(app_cfg.paths.db_path, clock)
    api = WorkerAPI(app_cfg, clock, notifier=RecordingNotifier())
    assert api.heartbeat("w", {})["mute"] is False
    mute.start(conn, clock, clock.now() + timedelta(hours=1))
    assert api.heartbeat("w", {})["mute"] is True
    clock.advance(3601)
    assert api.heartbeat("w", {})["mute"] is False
    conn.close()


def _worker(heartbeat_says, events, **kw):
    from jobpipe.worker.agent import Worker, WorkerCfg

    class Core:
        def heartbeat(self, info):
            events.append(info.get("state"))
            return heartbeat_says

    return Worker(WorkerCfg(core_url="http://x", token="t", solver="none"), {}, Core(), lambda p: None,
                  sleep=lambda s: None, **kw)


def test_no_window_for_a_captcha_while_muted(clock):
    from jobpipe.worker.appliers import Applier, load_appliers

    from .conftest import REPO
    from .test_apply import FakePage

    events = []

    class Shown(FakePage):
        def show(self):
            events.append("show")

        def hide(self):
            events.append("hide")

    page = Shown('<div class="g-recaptcha"></div>')
    cfg = load_appliers(REPO / "config.example" / "appliers.yaml").platforms["greenhouse"]
    w = _worker({"mute": True}, events)
    assert w._wait_captcha(Applier(cfg, page), {"url": "https://x"}) is False
    assert events == ["waiting for the owner to solve a captcha"]        # the VM was asked, no window, no wait
    assert w.muted is True


def test_no_window_for_a_captcha_after_the_click_while_muted():
    from jobpipe.worker.appliers import Applier, load_appliers

    from .conftest import REPO
    from .test_apply import FakePage

    events = []

    class Shown(FakePage):
        def show(self):
            events.append("show")

        def hide(self):
            events.append("hide")

    page = Shown('<div class="g-recaptcha"></div>')
    cfg = load_appliers(REPO / "config.example" / "appliers.yaml").platforms["greenhouse"]
    w = _worker({"mute": True}, events)
    polled = []
    assert w._owner_solves(Applier(cfg, page), {"url": "https://x"}, lambda: polled.append(1) or "captcha") is False
    assert "show" not in events and polled == []


def test_the_worker_forgets_the_quiet_when_the_vm_says_it_is_over():
    shown = []
    w = _worker({}, [], on_view=shown.append)
    w.apply_heartbeat({"view": True, "mute": True})
    w.apply_heartbeat({"view": True})                  # an older VM without the key: the last answer stands
    w.apply_heartbeat({"view": True, "mute": False})
    w.apply_heartbeat({"view": False, "mute": False})
    assert shown == [False, False, True, False]        # /view does not show windows while the quiet lasts


@pytest.mark.parametrize("arg", ["1 месяц", "1 month", "2 moons", "1h30"])
def test_a_word_that_is_no_unit_is_refused_not_read_as_a_minute(arg, clock):
    with pytest.raises(ValueError):
        mute.parse(arg, clock.now(), TZ)


def test_a_huge_length_is_the_longest_one(clock):
    assert mute.parse("9" * 30 + "d", clock.now(), TZ) - clock.now() == mute.LONGEST
