"""Failed applications in the daily digest (ADR 0038). The error texts are the ones the worker reported on
2026-12-10..13 (shortened); the companies and sites are synthetic."""
from __future__ import annotations

from contextlib import closing
from datetime import timedelta

import pytest

from jobpipe.adapters.notifier.telegram import RecordingNotifier
from jobpipe.adapters.storage.db import connect, open_db
from jobpipe.bot.app import BotService
from jobpipe.clock import iso
from jobpipe.services import control, digest, failures, mute
from jobpipe.services.events import create_entity, transition


@pytest.fixture
def conn(app_cfg, clock):
    return open_db(app_cfg.paths.db_path, clock)


def stamp(clock) -> str:
    return iso(clock.now())


def make_app(conn, clock, n, *, platform="generic", url=None, company="Acme", title="C++ Engineer"):
    create_entity(conn, clock, "job", f"j:{n}", columns={
        "source": "x", "kind": "ats", "company": company, "title": title,
        "url": url or f"https://jobs.example.test/{n}"})
    app = f"app:j:{n}"
    create_entity(conn, clock, "application", app, columns={"job_id": f"j:{n}", "idempotency_key": f"k{n}"},
                  data={"platform": platform})
    for s in ("tailoring", "ready", "filling"):
        transition(conn, clock, "application", app, s)
    return app


def fail(conn, clock, app, error="x", **kw):
    transition(conn, clock, "application", app, "apply_failed", actor=kw.pop("actor", "worker"),
               data={"error": error, **kw})


# --- the causes -------------------------------------------------------------------------------

@pytest.mark.parametrize("error, key", [
    ("not on the application form any more (https://jobs.example.test/my-profile): nothing was pressed", "left_form"),
    ("hh: every resume is hidden from employers (visibility) — not sent", "hh"),
    ("no form fields found on the page", "no_form"),
    ("no apply link in the HN post: the worker had followed the footer «Apply to YC» (a sign-up page); nothing was "
     "sent.", "no_form"),
    ("captcha or bot check after the click: nothing went out", "captcha"),
    ("captcha or bot check: the solver did not clear it (ADR 0031)", "captcha"),
    ("TimeoutError: Page.goto: Timeout 30000ms exceeded.", "timeout"),
    ("TimeoutError: Locator.click: Timeout 10000ms exceeded.", "timeout"),
    ("the form was refused: ✱ There was an error verifying your application. Please try again.", "refused"),
    ("the form was refused: File exceeds the maximum upload size", "refused"),
    ("submit selector not found: #submit_app, button[type=submit]", "submit_button"),
    ("the submit button could not be clicked (it stayed hidden): nothing was pressed", "submit_button"),
    ("required fields still empty after filling: Please share your salary expectations.", "empty_required"),
    ("Location: no option 'Almaty, Kazakhstan' in the list (saw: ['germany'])", "no_option"),
    ("ReadError: [WinError 10054] Удаленный хост принудительно разорвал существующее подключение", "network"),
    ("TargetClosedError: Page.wait_for_timeout: Target page, context or browser has been closed", "closed"),
    ("the browser closed during the task (laptop standby or a closed window)", "closed"),
    ("sign in needed", "login"),
    ("sign in needed on jobs.example.test", "login"),
    ("company application limit", "limit"),
    ("the submit task was never created for this attempt: nothing went out", "other"),
    ("Error: Locator.check: Element is not visible", "other"),
    ("", "other"),
    (None, "other"),
])
def test_an_error_text_belongs_to_one_cause(error, key):
    assert failures.classify(error)[0] == key


def test_a_closed_browser_is_not_counted_as_a_slow_page():
    assert failures.classify("Page.wait_for_timeout: Target page ... has been closed")[0] == "closed"


# --- what is collected --------------------------------------------------------------------------

def test_each_application_counts_once_by_its_latest_failure_inside_the_window(conn, clock):
    first, second, old = (make_app(conn, clock, n) for n in (1, 2, 3))
    fail(conn, clock, old, "sign in needed")                         # before the window
    clock.advance(3600)
    since = stamp(clock)
    clock.advance(60)
    fail(conn, clock, first, "no form fields found on the page")
    clock.advance(60)
    fail(conn, clock, second, "captcha or bot check")
    transition(conn, clock, "application", first, "filling")
    clock.advance(60)
    fail(conn, clock, first, "TimeoutError: Page.goto: Timeout 30000ms exceeded.")     # replaces the first one
    clock.advance(60)
    until = stamp(clock)
    clock.advance(60)
    fail(conn, clock, make_app(conn, clock, 4), "no form fields found on the page")    # after the window
    got = failures.collect(conn, since, until)
    assert [(f.app_id, f.error) for f in got] == [
        (second, "captcha or bot check"), (first, "TimeoutError: Page.goto: Timeout 30000ms exceeded.")]


def test_what_the_owner_did_and_an_automatic_second_go_are_not_failures(conn, clock):
    owner, retried, real = (make_app(conn, clock, n) for n in (1, 2, 3))
    since = stamp(clock)
    clock.advance(60)
    transition(conn, clock, "application", owner, "apply_failed", actor="owner")        # «не ушла», by his hand
    transition(conn, clock, "application", retried, "apply_failed", actor="apply",      # retry_unknown(): again
               data={"retry": "no confirmation after the click"})
    fail(conn, clock, real, "no form fields found on the page")
    assert [f.app_id for f in failures.collect(conn, since)] == [real]


def test_a_generic_form_is_named_by_its_site_and_a_platform_by_its_name(conn, clock):
    a = make_app(conn, clock, 1, url="https://www.jobs.example.test/1")
    b = make_app(conn, clock, 2, platform="hh", url="https://almaty.hh.kz/vacancy/2")
    since = stamp(clock)
    clock.advance(60)
    fail(conn, clock, a)
    fail(conn, clock, b)
    assert {f.app_id: f.where for f in failures.collect(conn, since)} == {a: "jobs.example.test", b: "hh"}


# --- the text -----------------------------------------------------------------------------------

def test_the_summary_groups_by_cause_and_says_what_became_of_each_application(conn, clock):
    left = [make_app(conn, clock, n, url=f"https://jobs.example.test/{n}") for n in (1, 2, 3)]
    posts = [make_app(conn, clock, n, url=f"https://news.example.test/item?id={n}") for n in (4, 5, 6, 7, 8)]
    hh = make_app(conn, clock, 9, platform="hh", url="https://almaty.hh.kz/vacancy/9", title="Backend")
    since = stamp(clock)
    clock.advance(60)
    for app in left:
        fail(conn, clock, app, "not on the application form any more (https://jobs.example.test/my-profile): "
                               "nothing was pressed")
    for app in posts:
        fail(conn, clock, app, "no form fields found on the page")
    fail(conn, clock, hh, "hh: every resume is hidden from employers (visibility) — not sent")
    transition(conn, clock, "application", left[0], "filling")                  # tried again by the morning requeue...
    transition(conn, clock, "application", left[0], "submitting")
    transition(conn, clock, "application", left[0], "applied")                  # ...and sent
    conn.execute("UPDATE applications SET data_json = json_set(data_json, '$.owner_manual', json('true')) "
                 "WHERE id = ?", (posts[0],))                                   # three tries used: it is in /pending
    text = failures.summary(conn, since)
    lines = text.splitlines()
    assert lines[0] == ("Не вышло с прошлой сводки: 9. Сейчас: ушли при повторе 1, повторю сама 7, "
                        "ждут тебя в /pending 1.")
    assert lines[1].startswith("• нет формы и ссылки Apply (пост, письмо): 5 (news.example.test 5)")    # the biggest
    assert lines[2:7] == [f"   https://news.example.test/item?id={n}" for n in (4, 5, 6, 7, 8)]         # all five links
    assert lines[7].startswith("• страница ушла с формы: 3 (jobs.example.test 3), напр. Acme — C++ Engineer")
    assert lines[8].startswith("• hh: окно отклика: 1 (hh 1)")
    assert len(lines) == 9


def test_pages_without_a_form_list_their_links_up_to_the_cap_and_count_the_rest(conn, clock):
    """These are for the owner's hands, so the links are the point; a long day does not make a long digest."""
    posts = [make_app(conn, clock, n, url=f"https://news.example.test/item?id={n}") for n in range(1, 11)]
    since = stamp(clock)
    clock.advance(60)
    for app in posts:
        fail(conn, clock, app, "no form fields found on the page")
    lines = failures.summary(conn, since).splitlines()
    assert lines[1].startswith("• нет формы и ссылки Apply (пост, письмо): 10 (news.example.test 10)")
    assert lines[2:10] == [f"   https://news.example.test/item?id={n}" for n in range(3, 11)]       # the last eight
    assert lines[10] == "   …и ещё 2 (после третьей попытки будут в /pending)"
    assert len(lines) == 11


def test_an_example_carries_what_the_form_said_where_that_helps(conn, clock):
    a, b, c = (make_app(conn, clock, n) for n in (1, 2, 3))
    since = stamp(clock)
    clock.advance(60)
    fail(conn, clock, a, "required fields still empty after filling: What is your desired gross annual salary?")
    fail(conn, clock, b, "Location: no option 'Almaty' in the list (saw: [])")
    fail(conn, clock, c, "TimeoutError: Page.goto: Timeout 30000ms exceeded.\nCall log:\n  - navigating to \"https://x\"")
    text = failures.summary(conn, since)
    assert "напр. Acme — C++ Engineer: What is your desired gross annual salary?" in text
    assert "напр. Acme — C++ Engineer: Location: no option 'Almaty' in the list (saw: [])" in text
    assert "Call log" not in text and "navigating" not in text


def test_causes_past_the_eighth_are_counted_not_listed(conn, clock):
    errors = ["not on the application form any more (https://x/y)", "sign in needed", "no form fields found",
              "captcha or bot check", "company application limit", "required fields still empty after filling: A",
              "the form was refused: B", "submit selector not found: #s", "Location: no option 'A' in the list",
              "hh: every resume is hidden", "something nobody foresaw"]
    apps = [make_app(conn, clock, n) for n in range(len(errors))]
    since = stamp(clock)
    clock.advance(60)
    for app, error in zip(apps, errors, strict=True):
        fail(conn, clock, app, error)
    lines = failures.summary(conn, since).splitlines()
    assert lines[0].startswith("Не вышло с прошлой сводки: 11.")
    assert len([x for x in lines if x.startswith("• ")]) == failures.MAX_CAUSES == 8
    assert lines[-1] == "…и ещё причин: 3, заявок: 3"


def test_nothing_failed_nothing_said(conn, clock):
    assert failures.summary(conn, stamp(clock)) == ""


def test_the_window_starts_at_the_last_summary_and_a_first_one_looks_a_day_back(conn, clock):
    assert failures.window_start(conn, clock) == iso(clock.now() - timedelta(hours=failures.WINDOW_H))
    until = stamp(clock)
    failures.mark_reported(conn, clock, until)
    clock.advance(7200)
    assert failures.window_start(conn, clock) == until


# --- in the digest ------------------------------------------------------------------------------

def test_the_digest_carries_the_failures_once(conn, clock):
    a, b = make_app(conn, clock, 1), make_app(conn, clock, 2)
    clock.advance(60)
    fail(conn, clock, a, "no form fields found on the page")
    fail(conn, clock, b, "captcha or bot check")
    clock.advance(60)
    notifier = RecordingNotifier()
    sent = digest.send(conn, clock, notifier, "Asia/Almaty", 40)
    assert sent is not None and "Не вышло с прошлой сводки: 2." in notifier.messages[0]
    clock.advance(3600)
    again = RecordingNotifier()
    digest.send(conn, clock, again, "Asia/Almaty", 40)
    assert "Не вышло" not in again.messages[0]                         # told once
    clock.advance(60)
    fail(conn, clock, make_app(conn, clock, 3), "no form fields found on the page")
    clock.advance(60)
    third = RecordingNotifier()
    digest.send(conn, clock, third, "Asia/Almaty", 40)
    assert "Не вышло с прошлой сводки: 1." in third.messages[0]        # only what came after the last one


def test_a_muted_or_undelivered_digest_loses_no_failure(conn, clock):
    a = make_app(conn, clock, 1)
    clock.advance(60)
    assert digest.send(conn, clock, RecordingNotifier(), "Asia/Almaty", 40) is not None         # the mark is set
    clock.advance(60)
    fail(conn, clock, a, "no form fields found on the page")
    clock.advance(60)
    mute.start(conn, clock, clock.now() + timedelta(hours=1))
    held = RecordingNotifier()
    assert digest.send(conn, clock, held, "Asia/Almaty", 40) is None and held.messages == []     # muted: skipped
    mute.stop(conn, clock)

    class Down(RecordingNotifier):
        def send(self, text, *, silent=False, **kw):
            return False

    assert digest.send(conn, clock, Down(), "Asia/Almaty", 40) is None                            # Telegram refused
    clock.advance(3 * 86400)                                                                       # days pass
    ok = RecordingNotifier()
    digest.send(conn, clock, ok, "Asia/Almaty", 40)
    assert "Не вышло с прошлой сводки: 1." in ok.messages[0]


def test_a_failure_while_the_digest_is_being_sent_is_in_the_next_digest_not_lost(conn, clock):
    """The mark is the moment the summary looked up to, not the moment the send ended."""
    a = make_app(conn, clock, 1)
    clock.advance(60)

    class Racing(RecordingNotifier):
        def send(self, text, *, silent=False, buttons=None):
            clock.advance(5)
            fail(conn, clock, a, "no form fields found on the page")       # after the build, before the mark
            clock.advance(5)
            return super().send(text, silent=silent, buttons=buttons)

    assert digest.send(conn, clock, Racing(), "Asia/Almaty", 40) is not None
    assert [f.app_id for f in failures.collect(conn, failures.window_start(conn, clock))] == [a]


# --- /failures ----------------------------------------------------------------------------------

def test_failures_on_demand_shows_what_the_next_digest_will_say(app_cfg, clock):
    conn = open_db(app_cfg.paths.db_path, clock)
    svc = BotService(app_cfg, clock)
    assert svc.failures_text() == "С прошлой сводки ничего не упало."
    app = make_app(conn, clock, 1)
    clock.advance(60)
    fail(conn, clock, app, "no form fields found on the page")
    conn.commit()
    assert "Не вышло с прошлой сводки: 1." in svc.failures_text()
    with closing(connect(app_cfg.paths.db_path)) as c2:
        assert control.get_flag(c2, failures.REPORTED) is None        # looking does not move the mark


# --- a site where everything fails the same way --------------------------------------------------------

def test_a_site_is_stuck_after_the_same_failure_in_a_row(conn, clock):
    site = "https://jobs.stuck.example/"
    apps = [make_app(conn, clock, i, url=f"{site}{i}") for i in range(4)]
    for app in apps[:3]:
        fail(conn, clock, app, "TimeoutError: Page.goto: Timeout 30000ms exceeded.")
    assert failures.stuck_sites(conn, clock, 4) == {} == failures.stuck_sites(conn, clock, None)
    assert failures.stuck_sites(conn, clock, 3) == {"jobs.stuck.example": (3, "таймаут на странице")}
    fail(conn, clock, apps[3], "captcha or bot check")                                # another reason: not in a row
    assert failures.stuck_sites(conn, clock, 3) == {}


def test_a_success_or_a_day_ends_the_wait_and_a_form_question_never_starts_it(conn, clock):
    for i in range(3):
        fail(conn, clock, make_app(conn, clock, i, platform="lever"), "captcha or bot check")
        fail(conn, clock, make_app(conn, clock, 10 + i, platform="ashby"), "required fields still empty: Phone")
        fail(conn, clock, make_app(conn, clock, 20 + i, platform="hh"), "ConnectError: gone")
    assert set(failures.stuck_sites(conn, clock, 3)) == {"lever"}
    clock.advance(25 * 3600)
    assert failures.stuck_sites(conn, clock, 3) == {}
    fail(conn, clock, make_app(conn, clock, 30, platform="lever"), "captcha or bot check")
    assert failures.stuck_sites(conn, clock, 3)["lever"][0] == 4                      # still the same: wait again
    app = make_app(conn, clock, 31, platform="lever")
    transition(conn, clock, "application", app, "submitting")
    transition(conn, clock, "application", app, "applied", actor="worker")
    assert failures.stuck_sites(conn, clock, 3) == {}
