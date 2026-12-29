"""S4 end to end without a browser: real DB, real WorkerAPI logic, real Worker and Applier, fake Page.

FakeCore calls the WorkerAPI's sync methods directly (the HTTP layer is tested separately in
test_worker_api.py), so the full fill -> decide -> submit flow runs against the orchestrator.
"""
import json
import re
import shutil
from datetime import UTC, datetime
from pathlib import Path

import pytest

from jobpipe.adapters.notifier.telegram import RecordingNotifier
from jobpipe.adapters.storage.db import open_db
from jobpipe.api.worker import WorkerAPI
from jobpipe.clock import iso
from jobpipe.config.settings import PolicyCfg
from jobpipe.services import apply as ap
from jobpipe.services import control
from jobpipe.services import kb as kbmod
from jobpipe.services.events import create_entity, transition
from jobpipe.services.forms import FormField, resolve
from jobpipe.services.queue import Queue
from jobpipe.worker.agent import Worker, WorkerCfg
from jobpipe.worker.appliers import load_appliers

from .conftest import REPO

FORM = (REPO / "tests" / "fixtures" / "forms" / "greenhouse_like.html").read_text(encoding="utf-8")
SALARY_FIELD = ('<div><label for="q_sal">What are your salary expectations? *</label>'
                '<input type="text" id="q_sal" name="answers[9]" required></div>')
CONFIRM = "<html><body><h1>Thank you for applying!</h1></body></html>"
KB = kbmod.load(REPO / "config.example" / "kb")


class FakePage:
    def __init__(self, html, confirm_html=CONFIRM, captcha=False):
        self.page_html = html
        self.confirm_html = confirm_html
        self.captcha = captcha
        self.actions = []

    def goto(self, url):
        self.actions.append(("goto", url))

    def html(self):
        return ('<div class="g-recaptcha"></div>' if self.captcha else "") + self.page_html

    def url(self):
        return "https://x"

    def fill(self, key, value):
        self.actions.append(("fill", key, value))

    def choose(self, key, option, kind):
        self.actions.append(("choose", key, option))

    def upload(self, key, path):
        assert Path(path).exists()
        self.actions.append(("upload", key))

    def click(self, selector):
        self.actions.append(("click", selector))
        if "submit" in selector:
            self.page_html = self.confirm_html

    def exists(self, selector):
        return any(s.strip().lstrip("#") in self.page_html for s in selector.split(","))

    def count(self, selector):
        return 1 if self.exists(selector) else 0

    def screenshot(self, path):
        Path(path).write_bytes(b"\x89PNG fake")

    def wait(self, seconds):
        pass

    def close(self):
        self.actions.append(("close",))


class FakeCore:
    def __init__(self, api: WorkerAPI):
        self.api = api
        self.paused_before_click = False
        self.inline = False          # ADR 0035 tests turn it on; the rest test the queued submit

    def heartbeat(self, info):
        out = self.api.heartbeat("laptop", info)
        if info.get("state") == "about to submit" and self.paused_before_click:
            return {"paused": True}
        return out

    def lease(self, wait=0):
        return self.api.lease_once("laptop")

    def resolve(self, app_id, fields):
        return self.api.resolve(app_id, [f.model_dump() for f in fields])

    def artifact(self, app_id, name, dest):
        shutil.copy(self.api.artifact_path(app_id, name), dest)
        return dest

    def result(self, task, kind, result, screenshot, inline=False):
        shot = None
        if screenshot is not None and Path(screenshot).exists():
            shot = self.api.screenshot_dir(task["app_id"]) / f"{kind}.png"
            shutil.copy(screenshot, shot)
        return self.api.result({"task_id": task["task_id"], "kind": kind, "app_id": task["app_id"],
                                "result": result, "inline": inline and self.inline, "worker": "test"}, shot)


@pytest.fixture
def env(app_cfg, clock, tmp_path):
    conn = open_db(app_cfg.paths.db_path, clock)
    app_cfg.policy = PolicyCfg()
    create_entity(conn, clock, "job", "gh:acme:1", columns={
        "source": "greenhouse", "kind": "ats", "company": "Acme", "title": "C++ Engineer", "country": "NL",
        "url": "https://job-boards.greenhouse.io/acme/jobs/1"}, data={"lang": "en"})
    for s in ("prefiltered", "labeled", "shortlisted"):
        transition(conn, clock, "job", "gh:acme:1", s)
    art = tmp_path / "art"
    art.mkdir()
    (art / "cv.tex").write_text("\\documentclass{article}", encoding="utf-8")
    (art / "letter.txt").write_text("I would like to join Acme.", encoding="utf-8")
    (art / "cv.pdf").write_bytes(b"%PDF-1.4 fake")
    create_entity(conn, clock, "application", "app:gh:acme:1",
                  columns={"job_id": "gh:acme:1", "idempotency_key": "apply:acme:gh:acme:1"},
                  data={"approved_cv": True, "artifacts": {"tex": str(art / "cv.tex"), "pdf": str(art / "cv.pdf"),
                                                           "letter": str(art / "letter.txt")}})
    for s in ("tailoring", "ready"):
        transition(conn, clock, "application", "app:gh:acme:1", s)
    notifier = RecordingNotifier()
    api = WorkerAPI(app_cfg, clock, notifier=notifier, kb_loader=lambda: KB)
    q = Queue(conn, clock, app_cfg.settings.queue)
    appliers = load_appliers(REPO / "config.example" / "appliers.yaml").platforms
    return conn, q, api, notifier, appliers


def state(conn):
    return conn.execute("SELECT state FROM applications").fetchone()[0]


def data(conn):
    return json.loads(conn.execute("SELECT data_json FROM applications").fetchone()[0])


def run_next(env, page, core=None):
    _conn, _q, api, _notifier, appliers = env
    core = core or FakeCore(api)
    worker = Worker(WorkerCfg(core_url="x", token="t", captcha_wait_s=20), appliers, core, lambda p: page,
                    sleep=lambda s: None)
    task = core.lease()
    assert task, "a task was expected"
    return worker.handle(task)


# --- forms ------------------------------------------------------------------------------------


def test_resolve_greenhouse_like_form():
    from jobpipe.worker.scan import scan_form

    res = resolve(scan_form(FORM), KB, PolicyCfg(), job_country="NL", cv_path="artifact:a:tex", letter="Hi")
    by_key = {a.key: a.value for a in res.answers}
    assert by_key["#first_name"] == "Alex" and by_key["#email"] == "alex@example.com"
    assert by_key["#q_auth"] == "No" and by_key["#q_spons"] == "Yes"         # NL needs sponsorship
    assert by_key["#q_notice"].startswith("Two weeks") and by_key['[name="relocation"]'] == "Yes"
    assert by_key["#resume"] == "artifact:a:tex" and by_key["#cover_letter_text"] == "Hi"
    assert not res.unanswered and "#q_hear" not in by_key                   # optional, unknown: left empty
    res_kz = resolve(scan_form(FORM), KB, PolicyCfg(), job_country="KZ")
    assert {a.key: a.value for a in res_kz.answers}["#q_spons"] == "No"
    res_unknown = resolve(scan_form(FORM), KB, PolicyCfg(), job_country=None)
    assert {f.key for f in res_unknown.unanswered} == {"#q_spons", "#resume"}  # no CV given
    # the question names the country itself (the Netherlands): settled without the job's country
    assert {a.key: a.value for a in res_unknown.answers}["#q_auth"] == "No"


def test_salary_question_is_unanswered_by_default():
    f = [FormField(key="#s", label="Salary expectations", required=True)]
    res = resolve(f, KB, PolicyCfg(), job_country="NL")
    assert res.unanswered and "compensation" in res.topics_asked and not res.topics_preapproved


# --- schedule -----------------------------------------------------------------------------------


def test_schedule_only_approved_and_supported(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    assert ap.schedule(conn, clock, app_cfg, q, notifier) == ["app:gh:acme:1"]
    assert state(conn) == "filling" and q.counts() == {"pending": 1}
    assert ap.platform_of("https://hh.kz/vacancy/1") == "hh" and ap.platform_of("https://acme.com/jobs") == "generic"


def test_any_site_goes_to_the_generic_applier(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    conn.execute("UPDATE jobs SET url = 'https://weworkremotely.com/remote-jobs/acme-eng', source = 'wwr'")
    assert ap.schedule(conn, clock, app_cfg, q, notifier) == ["app:gh:acme:1"]
    assert not any("Подай вручную" in m for m in notifier.messages)


def test_unsupported_platform_notified_once(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    app_cfg.policy.apply_platforms = ["greenhouse", "lever", "ashby", "hh"]      # generic switched off
    conn.execute("UPDATE jobs SET url = 'https://careers.acme.com/1', source = 'hn'")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    ap.schedule(conn, clock, app_cfg, q, notifier)
    assert sum("Подай вручную" in m for m in notifier.messages) == 1 and state(conn) == "ready"


# --- full flows ---------------------------------------------------------------------------------


def test_dry_run_by_default_fills_but_never_clicks(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    ap.schedule(conn, clock, app_cfg, q, notifier)
    page = FakePage(FORM)
    out = run_next(env, page)
    assert out["outcome"] == "dry_run" and state(conn) == "awaiting_approval"
    assert not any(a[0] == "click" for a in page.actions)
    assert ("upload", "#resume") in page.actions and ("choose", "#q_spons", "Yes") in page.actions
    assert "DRY RUN" in notifier.messages[-1] and notifier.files[-1][0].endswith(".png")
    rowid = conn.execute("SELECT rowid FROM applications").fetchone()[0]
    assert "Понятно" in notifier.buttons[-1][0][0][0]
    assert "dry run" in ap.owner_decision(conn, clock, q, "dry", rowid) and state(conn) == "ready"


def test_auto_submit_when_every_check_passes(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    assert run_next(env, FakePage(FORM))["outcome"] == "submit"
    assert state(conn) == "submitting"
    assert control.SideEffects(conn, clock).status("apply:acme:gh:acme:1") == "planned"
    page = FakePage(FORM)
    assert run_next(env, page)["outcome"] == "applied"
    assert ("click", "#submit_app, button[type=submit]") in page.actions
    assert state(conn) == "applied" and "✅ Отправлено" in notifier.messages[-1]
    assert control.SideEffects(conn, clock).status("apply:acme:gh:acme:1") == "done"


def test_auto_submit_clicks_in_the_filled_page(env, app_cfg, clock):
    # ADR 0035: decide_apply() says submit, the VM hands the submit task back in the fill's answer and
    # the worker clicks in the page it filled: the form is opened and filled once.
    conn, q, api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    core = FakeCore(api)
    core.inline = True
    page = FakePage(FORM)
    assert run_next(env, page, core)["outcome"] == "applied"
    assert sum(1 for a in page.actions if a[0] == "goto") == 1                  # one visit, not two
    assert ("click", "#submit_app, button[type=submit]") in page.actions
    assert state(conn) == "applied"
    assert control.SideEffects(conn, clock).status("apply:acme:gh:acme:1") == "done"
    assert conn.execute("SELECT COUNT(*) FROM tasks WHERE status != 'done'").fetchone()[0] == 0


def test_unanswered_question_on_approve_goes_to_questions_then_sends(env, app_cfg, clock):
    """Approve with an unanswered required question: nothing is queued to bounce; the question goes to
    /questions (the owner, 2026-12-05: never "edit kb/answers.yaml"). Once the KB answers it (and the
    policy allows it), the application is filled again and sent."""
    conn, q, api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    pet = ('<div><label for="q_fde">Do you have 8+ years in a customer facing role? *</label>'
           '<input type="text" id="q_fde" name="answers[8]" required></div>')
    form = FORM.replace("</form>", pet + "</form>")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    assert run_next(env, FakePage(form))["outcome"] == "ask"
    assert state(conn) == "awaiting_approval"
    rowid = conn.execute("SELECT rowid FROM applications").fetchone()[0]
    reply = ap.owner_decision(conn, clock, q, "ok", rowid)
    assert "/questions" in reply and "answers.yaml" not in reply
    assert state(conn) == "awaiting_approval"
    assert conn.execute("SELECT COUNT(*) FROM tasks WHERE type = 'apply.submit'").fetchone()[0] == 0
    assert conn.execute("SELECT COUNT(*) FROM questions WHERE label LIKE '%customer facing%'").fetchone()[0] == 1
    # the owner answers in /questions, the answer lands in the KB: filled again, then sent
    kb2 = KB.model_copy(update={"answers": [*KB.answers, kbmod.Answer(topic="experience",
                                                                     question_patterns=["customer facing"],
                                                                     answer="No")]})
    api.kb_loader = lambda: kb2
    assert ap.refill_answerable(conn, clock, app_cfg, kb2) == 1 and state(conn) == "ready"
    ap.schedule(conn, clock, app_cfg, q, notifier)
    assert run_next(env, FakePage(form))["outcome"] == "submit"
    assert run_next(env, FakePage(form))["outcome"] == "applied"


def test_changed_form_goes_back_to_owner_and_frees_the_key(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, FakePage(FORM))
    page = FakePage(FORM.replace("</form>", SALARY_FIELD + "</form>"))
    # an automatic submit whose form changed is filled again once, quietly (nothing was clicked)
    assert run_next(env, page)["outcome"] == "refill"
    assert not any(a[0] == "click" for a in page.actions) and state(conn) == "ready"
    assert control.SideEffects(conn, clock).status("apply:acme:gh:acme:1") is None
    # the refill sees the new required salary question: now it is the owner's
    ap.schedule(conn, clock, app_cfg, q, notifier)
    assert run_next(env, page)["outcome"] == "ask" and state(conn) == "awaiting_approval"


def test_pause_right_before_click(env, app_cfg, clock):
    conn, q, api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, FakePage(FORM))
    core = FakeCore(api)
    core.paused_before_click = True
    page = FakePage(FORM)
    assert run_next(env, page, core)["outcome"] == "failed"
    assert not any(a[0] == "click" for a in page.actions) and state(conn) == "apply_failed"


def test_no_confirmation_means_unknown(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, FakePage(FORM))
    assert run_next(env, FakePage(FORM, confirm_html="<html>Something went wrong</html>"))["outcome"] == "unknown"
    assert state(conn) == "submit_unknown"
    assert control.SideEffects(conn, clock).status("apply:acme:gh:acme:1") == "unknown"
    assert "effects resolve" in notifier.messages[-1]


def test_captcha_waits_then_fails_without_bypass(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    ap.schedule(conn, clock, app_cfg, q, notifier)
    page = FakePage(FORM, captcha=True)
    for _ in range(ap.CAPTCHA_RETRIES):              # not solved in time: on to other sites, retried later
        run_next(env, page)
        assert state(conn) == "ready"
        data = json.loads(conn.execute("SELECT data_json FROM applications").fetchone()[0])
        assert data["deferred_until"] > iso(clock.now())
        assert ap.schedule(conn, clock, app_cfg, q, notifier) == []          # waits its 30 minutes
        clock.advance(31 * 60)
        assert ap.schedule(conn, clock, app_cfg, q, notifier) == ["app:gh:acme:1"]
    assert run_next(env, page)["outcome"] == "failed"   # after 3 tries: given up, the owner is told
    assert state(conn) == "apply_failed"
    assert any("капчу" in m for m in notifier.messages) and any("Капча" in m for m in notifier.messages)
    assert not any(a[0] in ("fill", "click") for a in page.actions)


def test_already_applied_blocks(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    se = control.SideEffects(conn, clock)
    se.plan("apply:acme:gh:acme:1", "submit")
    se.mark("apply:acme:gh:acme:1", "done")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    assert run_next(env, FakePage(FORM))["outcome"] == "block"
    assert state(conn) == "withdrawn"


def test_daily_cap_defers(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    app_cfg.policy.daily_caps["greenhouse"] = 0
    ap.schedule(conn, clock, app_cfg, q, notifier)
    assert run_next(env, FakePage(FORM))["outcome"] == "defer"
    assert state(conn) == "ready" and data(conn)["deferred_until"]
    assert ap.schedule(conn, clock, app_cfg, q, notifier) == []   # deferred: not picked again yet


# --- S4 review fixes ----------------------------------------------------------------------


def test_dry_run_report_is_sent_once_until_dry_run_is_off(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, FakePage(FORM))
    rowid = conn.execute("SELECT rowid FROM applications").fetchone()[0]
    ap.owner_decision(conn, clock, q, "dry", rowid)
    assert ap.schedule(conn, clock, app_cfg, q, notifier) == []          # no endless dry-run cards
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    assert ap.schedule(conn, clock, app_cfg, q, notifier) == ["app:gh:acme:1"]


def test_reclaimed_submit_is_never_handed_out_again(env, app_cfg, clock):
    conn, q, api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, FakePage(FORM))                                        # fill -> submit queued
    task = api.lease_once("laptop")                                      # worker takes the submit...
    assert task["type"] == ap.SUBMIT
    clock.advance(app_cfg.settings.queue.lease_seconds + 5)              # ...and dies after the click
    assert api.lease_once("laptop") is None                              # not handed out again
    assert state(conn) == "submit_unknown"
    assert control.SideEffects(conn, clock).status("apply:acme:gh:acme:1") == "unknown"
    assert any("Воркер пропал" in m for m in notifier.messages)


class Boom(Exception):
    pass


def test_worker_crash_before_click_is_reported_not_left_hanging(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, FakePage(FORM))

    class Slow(FakePage):
        def fill(self, key, value):
            raise Boom("Timeout 30000ms exceeded")

    assert run_next(env, Slow(FORM))["outcome"] == "failed"
    assert state(conn) == "apply_failed"
    assert control.SideEffects(conn, clock).status("apply:acme:gh:acme:1") is None   # nothing went out


def test_worker_crash_during_click_is_unknown(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, FakePage(FORM))

    class DiesOnClick(FakePage):
        def click(self, selector):
            raise Boom("Target closed")

    assert run_next(env, DiesOnClick(FORM))["outcome"] == "unknown"
    assert state(conn) == "submit_unknown"


HIDDEN_CLICK = (
    "Locator.click: Timeout 30000ms exceeded.\nCall log:\n"
    '  - waiting for locator("button[type=submit]").first\n'
    '    - locator resolved to <button type="submit" class="hidden" id="hcaptchaSubmitBtn"></button>\n'
    "  - attempting click action\n    2 x waiting for element to be visible, enabled and stable\n"
    "      - element is not visible\n    - retrying click action\n      - waiting 500ms\n")
CLICKED_THEN_STUCK = (
    "Locator.click: Timeout 30000ms exceeded.\nCall log:\n  - attempting click action\n"
    "  - performing click action\n  - click action done\n  - waiting for scheduled navigations to finish\n")


def _playwright_timeout(message):
    return type("TimeoutError", (Exception,), {})(message)      # Playwright's own class name


def test_a_click_that_never_reached_the_button_is_a_failure_not_unknown(env, app_cfg, clock):
    """76 of 76 click timeouts in the worker log were the hidden hCaptcha helper button (nothing pressed),
    and every one was reported as «may have been sent» (2026-12-12)."""
    conn, q, _api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, FakePage(FORM))

    class Hidden(FakePage):
        def click(self, selector):
            raise _playwright_timeout(HIDDEN_CLICK)

    assert run_next(env, Hidden(FORM))["outcome"] == "failed"
    assert state(conn) == "apply_failed"
    last = conn.execute("SELECT data_json FROM events WHERE entity_id = 'app:gh:acme:1' "
                        "AND to_state = 'apply_failed' ORDER BY id DESC LIMIT 1").fetchone()[0]
    assert "stayed hidden" in json.loads(last)["error"]


def test_a_click_that_was_performed_before_the_timeout_stays_unknown(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, FakePage(FORM))

    class Stuck(FakePage):
        def click(self, selector):
            raise _playwright_timeout(CLICKED_THEN_STUCK)

    assert run_next(env, Stuck(FORM))["outcome"] == "unknown"
    assert state(conn) == "submit_unknown"


def test_click_classification_and_outcome_line():
    from jobpipe.worker.agent import _submit_failure, click_never_happened, click_reason, outcome_text

    # hh: the first click may itself be the response, so a later timeout stays «unknown»
    assert _submit_failure(_playwright_timeout(HIDDEN_CLICK), "e", True, True)["clicked"] is True
    assert _submit_failure(_playwright_timeout(HIDDEN_CLICK), "e", True, False)["clicked"] is False
    assert _submit_failure(_playwright_timeout(HIDDEN_CLICK), "e", False)["clicked"] is False
    assert click_never_happened(_playwright_timeout(HIDDEN_CLICK))
    assert not click_never_happened(_playwright_timeout(CLICKED_THEN_STUCK))
    assert not click_never_happened(RuntimeError(HIDDEN_CLICK))                 # only Playwright's timeout
    assert not click_never_happened(_playwright_timeout("Page.goto: Timeout 30000ms exceeded."))
    assert click_reason(_playwright_timeout(HIDDEN_CLICK)) == "it stayed hidden"
    covered = ('Locator.click: Timeout 1ms.\n'
               '  - <div class="consent-modal"> from <div> subtree intercepts pointer events')
    assert click_reason(_playwright_timeout(covered)).startswith("covered by <div")
    assert outcome_text({"ok": True}) == "ok"
    assert outcome_text({"ok": False, "captcha": True, "error": "bot check"}) == "failed captcha [bot check]"
    assert outcome_text({"clicked": True, "confirmed": False}) == "clicked, NOT confirmed"
    assert outcome_text({"clicked": False, "error": "x"}) == "not sent [x]"
    assert outcome_text({"clicked": True, "confirmed": True}) == "confirmed"


def test_a_custom_drawn_radio_is_chosen_through_its_label():
    """Recruitee hides the <input> (display:none): even a forced check() fails with «Element is not visible»."""
    from jobpipe.worker.page import PlaywrightPage

    class Label:
        def __init__(self, box, works=True):
            self.box, self.works = box, works

        def click(self, timeout=None):
            self.box.checked = self.works

    class Found:
        def __init__(self, els):
            self.els = els

        def count(self):
            return len(self.els)

        @property
        def first(self):
            return self.els[0]

    class Box:
        def __init__(self, visible, label_works=True):
            self.visible, self.checked, self.label_works, self.forced = visible, False, label_works, []

        def is_visible(self):
            return self.visible

        def is_checked(self):
            return self.checked

        def check(self, force=False, timeout=None):
            self.forced.append(force)
            if not self.visible:
                raise RuntimeError("Locator.check: Element is not visible")
            self.checked = True

        def locator(self, selector):
            return Found([Label(self, self.label_works)])

    page = PlaywrightPage.__new__(PlaywrightPage)
    hidden = Box(visible=False)
    page._choose_input(hidden)
    assert hidden.checked                                                    # through the label
    shown = Box(visible=True)
    page._choose_input(shown)
    assert shown.checked and shown.forced == [False]                         # an ordinary radio: plain check()
    dead = Box(visible=False, label_works=False)
    with pytest.raises(RuntimeError, match="not visible"):                   # a click that changed nothing is a failure
        page._choose_input(dead)


def test_click_takes_the_first_visible_match_not_a_hidden_helper():
    import random

    from jobpipe.worker.page import PlaywrightPage

    class El:
        def __init__(self, visible):
            self.visible, self.clicked = visible, False

        def is_visible(self):
            return self.visible

        def click(self, delay=0):
            self.clicked = True

    class Loc:
        def __init__(self, els):
            self.els = els
            self.first = els[0]

        def count(self):
            return len(self.els)

        def nth(self, i):
            return self.els[i]

    class Fake:
        def __init__(self, els):
            self.els = els

        def locator(self, selector):
            return Loc(self.els)

    hidden, shown = El(False), El(True)
    page = PlaywrightPage.__new__(PlaywrightPage)
    page.rng = random.Random(1)
    page._approach = lambda loc: None
    page._page = Fake([hidden, shown])
    page.click("button[type=submit]")
    assert shown.clicked and not hidden.clicked
    only_hidden = El(False)
    page._page = Fake([only_hidden])
    page.click("button[type=submit]")                    # none on screen yet: wait for the first, as before
    assert only_hidden.clicked


def test_a_duplicate_submit_result_is_ignored_not_a_500(env, app_cfg, clock):
    """The answer to the first post was lost, the worker posted the same result again: the application is
    already `applied`. That raised StaleState, a 500, and the worker retried it for ~3 minutes (2026-12)."""
    conn, q, api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, FakePage(FORM))
    assert run_next(env, FakePage(FORM))["outcome"] == "applied"
    again = {"task_id": 999, "kind": "submit", "app_id": "app:gh:acme:1",
             "result": {"clicked": True, "confirmed": True}}
    assert api.result(again, None) == {"outcome": "stale"}
    assert state(conn) == "applied"                                     # nothing moved
    assert control.SideEffects(conn, clock).status("apply:acme:gh:acme:1") == "done"
    late = conn.execute("SELECT data_json FROM events WHERE entity_id = 'app:gh:acme:1' AND kind = 'late_result'"
                        ).fetchone()
    assert late is not None and json.loads(late[0])["confirmed"] is True


def test_a_submit_result_without_a_reservation_is_not_a_500(env, app_cfg, clock):
    """`se.resolve(key, 'reset')` raised KeyError when the reservation was already gone (15 times in the bot log)."""
    conn, _q, api, _notifier, _ = env
    assert state(conn) == "ready"                                       # never reserved, never submitted
    result = {"task_id": 999, "kind": "submit", "app_id": "app:gh:acme:1",
              "result": {"clicked": False, "error": "the submit button could not be clicked"}}
    assert api.result(result, None) == {"outcome": "stale"}
    assert state(conn) == "ready"


def test_pause_defers_without_a_12h_wait(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    ap.schedule(conn, clock, app_cfg, q, notifier)
    control.set_flag(conn, clock, control.PAUSED, "1")
    ap.on_fill_result(conn, clock, app_cfg, q, notifier, "app:gh:acme:1", ap.FillResult(ok=True, manifest_hash="h"))
    assert state(conn) == "ready" and "deferred_until" not in data(conn)



def test_apply_error_after_the_click_is_unknown_not_a_retry(env, app_cfg, clock):
    from jobpipe.worker.appliers import ApplyError

    conn, q, _api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, FakePage(FORM))

    class PostClickCheck(FakePage):
        def wait(self, s):
            if any(a[0] == "click" for a in self.actions):     # a check that runs after the click
                raise ApplyError("confirmation check failed")

    assert run_next(env, PostClickCheck(FORM))["outcome"] == "unknown"
    assert control.SideEffects(conn, clock).status("apply:acme:gh:acme:1") == "unknown"


def test_submit_lost_never_overwrites_a_known_outcome(env, app_cfg, clock):
    conn, _q, _api, _notifier, _ = env
    se = control.SideEffects(conn, clock)
    se.plan("apply:acme:gh:acme:1", "submit")
    se.mark("apply:acme:gh:acme:1", "done")
    ap.submit_lost(conn, clock, None, "app:gh:acme:1")
    assert se.status("apply:acme:gh:acme:1") == "done"


def test_a_lost_lease_never_frees_the_key_of_a_sent_application(env, app_cfg, clock):
    conn, _q, _api, notifier, _ = env
    app_cfg.policy.interrupted_submits = "retry"
    se = control.SideEffects(conn, clock)
    se.plan("apply:acme:gh:acme:1", "submit")
    se.mark("apply:acme:gh:acme:1", "done")
    for s in ("filling", "submitting", "applied"):
        ap.transition(conn, clock, "application", "app:gh:acme:1", s)
    told = len(notifier.messages)
    ap.submit_lost(conn, clock, notifier, "app:gh:acme:1", cfg=app_cfg)       # the lease of a result already here
    assert se.status("apply:acme:gh:acme:1") == "done" and state(conn) == "applied"
    assert len(notifier.messages) == told


def test_a_late_fill_result_reserves_nothing(env, app_cfg, clock):
    conn, q, _api, _notifier, _ = env
    with pytest.raises(ap.StaleState):
        ap._start_submit(conn, clock, q, "app:gh:acme:1", expected="filling")  # it is `ready` again
    assert control.SideEffects(conn, clock).status("apply:acme:gh:acme:1") is None


@pytest.mark.parametrize("url,platform", [
    ("https://job-boards.greenhouse.io/acme/jobs/1", "greenhouse"),
    ("https://boards.greenhouse.io/acme/jobs/1", "greenhouse"),
    ("https://jobs.lever.co/acme/1", "lever"),
    ("https://jobs.ashbyhq.com/acme/1", "ashby"),
    ("https://almaty.hh.kz/vacancy/1", "hh"),
    ("https://greenhouse.io.evil.example/x", "generic"),  # CodeQL: a lookalike is no trusted ATS, just a site
    ("https://fakeashbyhq.com/x", "generic"),
    ("https://notjobs.lever.co.example/x", "generic"),
    ("https://evilhh.kz/vacancy/1", "generic"),
])
def test_platform_of_matches_whole_domains_only(url, platform):
    assert ap.platform_of(url) == platform


def test_apply_link_skips_the_boards_own_account_pages():
    from jobpipe.worker.appliers import apply_link

    html = "<a href='/my-profile'>Apply now</a><a href='/login?next=/x'>Apply</a>"
    assert apply_link(html, "https://jobicy.com/jobs/1-x", r"apply") is None
    both = html + "<a href='https://acme.example/careers/7'>Apply on company site</a>"
    assert apply_link(both, "https://jobicy.com/jobs/1-x", r"apply") == "https://acme.example/careers/7"


def test_hacker_news_footer_apply_to_yc_is_not_the_job():
    """Every HN page ends with «Apply to YC»: with no apply link in the post, it was the only match and the worker
    went to YC's sign-in with the owner's e-mail, for 7 unrelated companies (2026-12-12)."""
    from jobpipe.worker.appliers import apply_link

    footer = ('<a href="item?id=1">1 day ago</a><a href="https://www.ycombinator.com/apply/">Apply to YC</a>'
              '<a href="mailto:jobs@acme.example">Apply by e-mail</a>')
    hn = "https://news.ycombinator.com/item?id=50357754"
    assert apply_link(footer, hn, r"\bapply\b") is None
    post = '<a href="https://acme.example/careers/7">Apply here</a>' + footer
    assert apply_link(post, hn, r"\bapply\b") == "https://acme.example/careers/7"
    # YC's job board itself is a real place to apply: only the startup application is excluded
    jobs = '<a href="https://www.workatastartup.com/jobs/123">Apply</a>'
    assert apply_link(jobs, hn, r"\bapply\b") == "https://www.workatastartup.com/jobs/123"


def test_generic_applier_follows_the_apply_link_to_the_employer_form():
    from jobpipe.worker.appliers import Applier, apply_link

    board = ('<html><a href="/remote-jobs">Jobs</a><a href="/apply-help">How to apply</a>'
             '<a class="btn" href="https://jobs.lever.co/acme/123?src=wwr">Apply for this position</a></html>')
    assert apply_link(board, "https://weworkremotely.com/remote-jobs/acme", r"\bapply for this") == \
        "https://jobs.lever.co/acme/123?src=wwr"
    assert apply_link("<a href='/x'>About</a>", "https://a.com", r"apply") is None
    assert apply_link("<a href='mailto:hr@acme.example'>Apply</a>", "https://a.com", r"apply") is None

    form = ('<form><label for="name">Full name</label><input id="name" name="name">'
            '<label for="cv">Resume</label><input id="cv" type="file" name="resume"></form>')

    class Hops(FakePage):
        def __init__(self):
            super().__init__(board)

        def goto(self, url):
            super().goto(url)
            if "lever" in url:
                self.page_html = form

    appliers = load_appliers(REPO / "config.example" / "appliers.yaml").platforms
    page = Hops()
    Applier(appliers["generic"], page).open("https://weworkremotely.com/remote-jobs/acme")
    assert page.actions[-1] == ("goto", "https://jobs.lever.co/acme/123/apply")     # lever: form path added
    assert Applier(appliers["generic"], page).scan()[0].label == "Full name"


def test_generic_applier_opens_a_form_hidden_behind_its_apply_button():
    # Recruitee (gravity9, 2026-12-13): the form is in the page, shown only after «Apply»; every field was skipped
    # as hidden and the fill failed with «required fields still empty».
    from jobpipe.worker.appliers import Applier

    form = ('<label for="n">Full name</label><input id="n" type="text">'
            '<label for="c">CV or resume</label><input id="c" type="file">')

    class Tabbed(FakePage):
        shown = False

        def visible(self, selector):
            return True if selector.startswith("button") else self.shown

        def click(self, selector):
            super().click(selector)
            self.shown = True

    appliers = load_appliers(REPO / "config.example" / "appliers.yaml").platforms
    page = Tabbed(form)
    Applier(appliers["generic"], page).open("https://gravity9.recruitee.com/o/test-engineer")
    assert page.shown and page.actions[-1][0] == "click"
    page = Tabbed(form)
    page.shown = True
    Applier(appliers["generic"], page).open("https://gravity9.recruitee.com/o/test-engineer")
    assert [a[0] for a in page.actions] == ["goto"]                       # a shown form: nothing is clicked


def test_generic_submit_prefers_the_application_forms_own_button():
    from jobpipe.worker.appliers import Applier

    appliers = load_appliers(REPO / "config.example" / "appliers.yaml").platforms
    form = ('<label for="n">Full name</label><input id="n"><label for="c">CV</label><input id="c" type="file">'
            '<button type="submit">Apply</button>')

    class WithForm(FakePage):
        def exists(self, selector):
            return selector.startswith("form:has(") or super().exists(selector)

    page = WithForm(form)
    applier = Applier(appliers["generic"], page)
    applier.open("https://www.arbeitnow.com/jobs/companies/heero/software-engineer-1")
    applier.scan()
    assert applier.submit() is True
    assert page.actions[-1] == ("click", appliers["generic"].submit_in_form)


def test_captcha_markers_only_match_challenges_a_person_must_solve():
    from jobpipe.worker.appliers import Applier

    cfg = load_appliers(REPO / "config.example" / "appliers.yaml").platforms["ashby"]
    invisible = '<script src="https://www.google.com/recaptcha/enterprise.js?render=k"></script><form></form>'
    assert not Applier(cfg, FakePage(invisible)).captcha()          # Ashby's invisible reCAPTCHA: no challenge
    for page in ('<div class="g-recaptcha" data-sitekey="k"></div>', "<title>Just a moment...</title>",
                 '<div class="cf-turnstile"></div>'):
        assert Applier(cfg, FakePage(page)).captcha()


def test_captcha_brings_the_offscreen_window_on_screen_and_back(env, app_cfg, clock, tmp_path):
    from jobpipe.worker.agent import Worker, WorkerCfg
    from jobpipe.worker.appliers import Applier

    events = []

    class Shown(FakePage):
        def show(self):
            events.append("show")
            self.page_html = "<form></form>"          # the owner solved it

        def hide(self):
            events.append("hide")

    page = Shown('<div class="g-recaptcha"></div>')
    cfg = load_appliers(REPO / "config.example" / "appliers.yaml").platforms["greenhouse"]

    class Core:
        def heartbeat(self, info):
            events.append(info.get("state"))
            return {}

    w = Worker(WorkerCfg(core_url="http://x", token="t"), {}, Core(), lambda p: page,
               sleep=lambda s: None)
    assert w._wait_captcha(Applier(cfg, page), {"url": "https://x"})
    assert events == ["waiting for the owner to solve a captcha", "show", "hide"]


def test_human_pause_stays_in_range_and_is_uniform():
    import random

    from jobpipe.worker.page import human_pause

    rng = random.Random(1)
    xs = [human_pause(rng, 0.4, 1.6) for _ in range(500)]
    assert min(xs) >= 0.4 and max(xs) <= 1.6 and 200 < sum(x < 1.0 for x in xs) < 300   # uniform


def test_worker_profiles_have_the_translate_bubble_off(tmp_path):
    from jobpipe.worker.page import quiet_profile

    prefs = tmp_path / "Default" / "Preferences"
    quiet_profile(tmp_path)
    assert json.loads(prefs.read_text(encoding="utf-8"))["translate"]["enabled"] is False
    prefs.write_text(json.dumps({"translate": {"enabled": True}, "profile": {"name": "x"}}), encoding="utf-8")
    quiet_profile(tmp_path)                                  # an existing profile keeps its other settings
    data = json.loads(prefs.read_text(encoding="utf-8"))
    assert data["translate"]["enabled"] is False and data["profile"]["name"] == "x"


def test_invisible_widgets_are_not_captchas():
    from jobpipe.worker.appliers import Applier

    cfg = load_appliers(REPO / "config.example" / "appliers.yaml").platforms["lever"]
    lever = '<form></form><div id="h-captcha" class="h-captcha" data-sitekey="k" data-size="invisible"></div>'
    assert not Applier(cfg, FakePage(lever)).captcha()           # Lever's invisible hCaptcha

    class Real(FakePage):                                        # the real browser decides by what is visible
        def __init__(self, html, shown):
            super().__init__(html)
            self.shown = shown

        def challenge_visible(self):
            return self.shown

    widget = '<div class="h-captcha" data-sitekey="k"></div>'
    assert not Applier(cfg, Real(widget, False)).captcha() and Applier(cfg, Real(lever, True)).captcha()


def test_ids_that_are_not_css_identifiers_get_attribute_keys():
    from jobpipe.worker.scan import scan_form

    html = ('<label for="3b20a0d7-46a0">Name</label><input id="3b20a0d7-46a0" name="n">'
            '<label for="email">Email</label><input id="email" name="e">')
    keys = [f.key for f in scan_form(html)]
    assert keys == ['[id="3b20a0d7-46a0"]', "#email"]           # Ashby ids start with a digit


def test_application_without_a_pdf_goes_back_to_tailoring_not_to_the_form(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    conn.execute("UPDATE applications SET data_json = json_remove(data_json, '$.artifacts.pdf')")
    assert ap.schedule(conn, clock, app_cfg, q, notifier) == []
    assert state(conn) == "draft"                       # the next tailor run renders the PDF


def test_answers_derived_without_new_claims():
    from jobpipe.services.forms import FormField as F

    fields = [F(key="#us", label="Will you require sponsorship to work in the US or Canada?", kind="buttons",
                required=True, options=["Yes", "No"]),
              F(key="#lin", label="Do you have experience with Linux and low-level debugging?", kind="buttons",
                required=True, options=["Yes", "No"]),
              F(key="#k8s", label="Have you worked with Erlang in production?", kind="buttons",
                required=True, options=["Yes", "No"]),
              F(key="#pn", label="Preferred Full Name", kind="text", required=True)]
    res = resolve(fields, KB, PolicyCfg(), job_country=None)
    got = {a.key: a.value for a in res.answers}
    assert got["#us"] == "Yes" and got["#pn"] == KB.profile.name
    assert got.get("#lin") == "Yes" or "linux" not in str(KB.profile.skills).lower()
    assert "#k8s" not in got                       # not in the KB: asked, never answered "No" by guess


def test_unknown_country_visa_can_be_settled_by_policy():
    from jobpipe.services.policy import needs_sponsorship

    assert needs_sponsorship(PolicyCfg(), None) is None                           # default: ask
    p = PolicyCfg(visa_when_country_unknown="needs_sponsorship")
    assert needs_sponsorship(p, None) is True and needs_sponsorship(p, "KZ") is False
    f = [FormField(key="#v", label="Do you require visa sponsorship?", kind="select", required=True,
                   options=["Yes", "No"])]
    assert {a.key: a.value for a in resolve(f, KB, p, job_country=None).answers}["#v"] == "Yes"


def test_visa_answer_saved_in_the_kb_is_used_and_does_not_block():
    from jobpipe.services.kb import Answer
    from jobpipe.services.policy import ApplyFacts, _sensitive_blockers

    kb = KB.model_copy(deep=True)
    kb.answers.append(Answer(topic="form", question_patterns=[r"^do\s+you\s+require\s+visa\s+sponsorship\?$"],
                             answer="Yes"))
    f = [FormField(key="#v", label="Do you require visa sponsorship?", kind="select", required=True,
                   options=["Yes", "No"])]
    res = resolve(f, kb, PolicyCfg(), job_country=None)
    assert {a.key: a.value for a in res.answers}["#v"] == "Yes" and "visa" in res.topics_preapproved
    facts = ApplyFacts(platform="greenhouse", protected=False, dry_run=False, paused=False, already_applied=False,
                       truth_ok=True, unanswered_questions=0, similar_role_warning=False, applied_today=0,
                       topics_asked=frozenset({"visa"}), topics_preapproved=frozenset({"visa"}), job_country=None)
    assert _sensitive_blockers(PolicyCfg(), facts) == []


def test_right_to_work_list_uses_the_owners_saved_answer_when_yes_no_fits_no_option():
    """Monzo, Octopus, Twilio, SpaceX (2026-12-11): the rule answers Yes/No, the form offers its own list.
    The rule's value fitted nothing, the saved answer was never tried, and the application was filled
    again every 15 minutes (590 refills in a week)."""
    from jobpipe.services.kb import Answer

    options = ["I'm a citizen or have permanent residency", "I have a visa which gives me temporary right to work",
               "I'd need Monzo to sponsor my visa to work in this location"]
    f = [FormField(key="#rtw", label="Please confirm your Right to Work status in the location where this job "
                   "is advertised.", kind="combobox", required=True, options=options)]
    res = resolve(f, KB, PolicyCfg(), job_country="GB")
    assert [a.key for a in res.answers] == [] and [u.key for u in res.unanswered] == ["#rtw"]   # nothing saved: ask

    kb = KB.model_copy(deep=True)
    kb.answers.append(Answer(topic="form", question_patterns=["right to work status"], answer=options[2]))
    res = resolve(f, kb, PolicyCfg(), job_country="GB")
    assert {a.key: a.value for a in res.answers} == {"#rtw": options[2]} and res.unanswered == []
    # the rule's own Yes/No still wins when the form has such options
    yn = [FormField(key="#a", label="Are you legally authorized to work in the United Kingdom?", kind="select",
                    required=True, options=["Yes", "No"])]
    kb.answers.append(Answer(topic="form", question_patterns=["legally authorized"], answer="Yes"))
    assert {a.key: a.value for a in resolve(yn, kb, PolicyCfg(), job_country="GB").answers} == {"#a": "No"}


def test_similar_roles_can_be_allowed():
    from jobpipe.services.policy import ApplyFacts, Route, decide_apply

    f = ApplyFacts(platform="greenhouse", protected=False, dry_run=False, paused=False, already_applied=False,
                   truth_ok=True, unanswered_questions=0, similar_role_warning=True, applied_today=0)
    assert decide_apply(PolicyCfg(), f).route is Route.ASK
    assert decide_apply(PolicyCfg(similar_roles="allow"), f).route is Route.SUBMIT


def test_emailed_code_after_the_click_waits_for_the_owner(env, app_cfg, clock):
    """Greenhouse asks for a code from the owner's e-mail after Submit: the window is shown and the
    worker waits; if the owner does not type it, the application is reported as NOT sent."""
    conn, q, _api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, FakePage(FORM))
    code_page = "<p>A verification code was sent to you. Enter the 8-character code</p>"
    page = FakePage(FORM, confirm_html=code_page)
    out = run_next(env, page)
    assert any(a[0] == "click" for a in page.actions)
    assert out["outcome"] != "applied" and "Нужен код из письма" in " ".join(notifier.messages)


def test_submit_outcomes_confirmation_new_text_only_and_field_errors():
    from jobpipe.worker.appliers import Applier, ApplyError

    cfg = load_appliers(REPO / "config.example" / "appliers.yaml").platforms["greenhouse"]
    # a phrase already in the page before the click is not a confirmation
    page = FakePage(FORM + "<p>Thank you for your interest in Acme.</p>",
                    confirm_html=FORM + "<p>Thank you for your interest in Acme.</p>")
    assert Applier(cfg, page).submit() is False
    # a field error after the click: the site refused, nothing went out
    page = FakePage(FORM, confirm_html=FORM + '<div class="helper-text--error">This field is required.</div>')
    a = Applier(cfg, page)
    with pytest.raises(ApplyError, match="refused"):
        a.submit()
    assert a.rejected
    # a generic confirmation that appears only after the click
    page = FakePage(FORM, confirm_html="<h1>Your application has been received</h1>")
    assert Applier(cfg, page).submit() is True


def test_code_sent_in_telegram_is_relayed_typed_and_submitted(env, app_cfg, clock):
    from jobpipe.bot.app import BotService
    from jobpipe.worker.appliers import Applier

    _conn, _q, api, notifier, _ = env
    api.heartbeat("laptop", {"captcha": "https://x/job", "state": "waiting for the owner to type the e-mailed code"})
    assert "Ищу письмо с кодом" in notifier.messages[-1]
    svc = BotService(app_cfg, clock)
    assert svc.code_pending() and "не похоже" in svc.take_owner_code("hello there!")
    assert "передал код" in svc.take_owner_code("5652 9053")
    assert api.take_code() == "56529053" and api.take_code() is None and not svc.code_pending()

    typed = []

    class CodePage(FakePage):
        def code_boxes(self, code):
            typed.append(code)
            self.page_html = "<h1>Thank you for applying</h1>"

    page = CodePage("<p>A verification code was sent. Enter the 8-character code</p><button type=submit>Go</button>")
    cfg = load_appliers(REPO / "config.example" / "appliers.yaml").platforms["greenhouse"]

    class Core:
        def __init__(self):
            self.codes = ["56529053"]

        def heartbeat(self, info):
            return {}

        def code(self):
            return self.codes.pop() if self.codes else None

    w = Worker(WorkerCfg(core_url="http://x", token="t"), {}, Core(), lambda p: page, sleep=lambda s: None)
    assert w._wait_code(Applier(cfg, page), {"url": "https://x/job"}) and typed == ["56529053"]


def test_more_answers_from_the_profile():
    from jobpipe.services.forms import FormField as F

    yn = ["Yes", "No"]
    fields = [F(key="#us", label="Are you a US person?", kind="buttons", required=True, options=yn),
              F(key="#pp", label="Passport Country", kind="text", required=True),
              F(key="#sf", label="Are you willing to work four days per week in our San Francisco office?",
                kind="buttons", required=True, options=yn),
              F(key="#bay", label="Are you currently based in the Bay Area?", kind="buttons", required=True,
                options=yn)]
    got = {a.key: a.value for a in resolve(fields, KB, PolicyCfg(), job_country=None).answers}
    assert got["#us"] == "No" and got["#pp"] == KB.profile.citizenship and got["#bay"] == "No"
    assert got.get("#sf") in ("Yes", None)          # Yes when the KB's remote answer accepts on-site


def test_interrupted_submit_is_retried_once_when_the_owner_chose_so(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    app_cfg.policy.interrupted_submits = "retry"
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, FakePage(FORM))
    assert state(conn) == "submitting"
    ap.submit_lost(conn, clock, notifier, "app:gh:acme:1", cfg=app_cfg)
    assert state(conn) == "filling" and control.SideEffects(conn, clock).status("apply:acme:gh:acme:1") is None
    conn.execute("UPDATE applications SET state = 'submitting' WHERE id = 'app:gh:acme:1'")
    ap.submit_lost(conn, clock, notifier, "app:gh:acme:1", cfg=app_cfg)     # only once
    assert state(conn) == "submit_unknown"


def test_no_approval_card_on_autopilot_when_disabled(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    app_cfg.policy.approval_cards = False
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    before = len(notifier.messages)
    assert run_next(env, FakePage(FORM.replace("</form>", SALARY_FIELD + "</form>")))["outcome"] == "ask"
    assert state(conn) == "awaiting_approval"
    assert not any("Отправить" in str(b) for b in notifier.buttons[before:])


def test_security_code_mail_is_parsed(env, app_cfg, clock):
    from email.message import EmailMessage

    from jobpipe.adapters.inbox.mail import security_code

    msg = EmailMessage()
    msg["From"] = "Greenhouse <no-reply@us.greenhouse-mail.io>"
    msg["Subject"] = "Security code for your application to Acme"
    msg["Date"] = "Tue, 01 Dec 2026 13:32:00 +0000"
    msg.set_content("Copy and paste this code into the security code field on your application: X7k29QpA\n"
                    "This code expires in 10 minutes.")
    code, subject, _ = security_code(msg.as_bytes())
    assert code == "X7k29QpA" and "Acme" in subject


def test_generic_applier_skips_a_newsletter_box_and_follows_apply():
    from jobpipe.worker.appliers import Applier, looks_like_application
    from jobpipe.worker.scan import scan_form

    board = ('<form><label for="nl">Email</label><input id="nl" type="email" name="newsletter"></form>'
             '<textarea name="text" aria-label="Add comment"></textarea>'
             '<a href="https://jobs.lever.co/acme/9">Apply for this position</a>')
    assert not looks_like_application(scan_form(board))
    form = ('<form><label for="n">Full name</label><input id="n" name="name">'
            '<label for="e">Email</label><input id="e" type="email" name="email">'
            '<label for="p">Phone</label><input id="p" type="tel" name="phone"></form>')
    assert looks_like_application(scan_form(form))
    newsletter = ('<label for="e">Email Address</label><input id="e" type="email">'
                  '<label for="f">First Name</label><input id="f"><label for="l">Last Name</label><input id="l">'
                  '<label for="c">Do you agree for Acme to contact you?</label><input id="c" type="checkbox">')
    assert not looks_like_application(scan_form(newsletter))     # G-Research's footer box, 2026-12-13

    class Hops(FakePage):
        def __init__(self):
            super().__init__(board)

        def goto(self, url):
            super().goto(url)
            if "lever" in url:
                self.page_html = form

    page = Hops()
    appliers = load_appliers(REPO / "config.example" / "appliers.yaml").platforms
    Applier(appliers["generic"], page).open("https://weworkremotely.com/remote-jobs/acme")
    assert page.actions[-1] == ("goto", "https://jobs.lever.co/acme/9/apply")


def test_hh_response_click_happens_only_at_submit():
    from jobpipe.worker.appliers import Applier

    cfg = load_appliers(REPO / "config.example" / "appliers.yaml").platforms["hh"]
    vacancy = '<h1>C++ dev</h1><a data-qa="vacancy-response-link-top">Откликнуться</a>'

    class HH(FakePage):
        def exists(self, selector):
            return selector.strip("[]").replace("data-qa=", 'data-qa="') .rstrip() in self.page_html or \
                ("vacancy-response-link-top]" in selector and "vacancy-response-link-top" in self.page_html) or \
                ("submit-popup" in selector and "submit-popup" in self.page_html)

        def click(self, selector):
            self.actions.append(("click", selector))
            if "link-top" in selector:
                self.page_html = '<div data-qa="vacancy-response-submit-popup">Откликнуться</div>'
            elif "submit-popup" in selector:
                self.page_html = '<p>Резюме доставлено</p><a data-qa="vacancy-response-link-view-topic">Чат</a>'

    page = HH(vacancy)
    a = Applier(cfg, page)
    a.open("https://hh.kz/vacancy/1")
    assert [f.key for f in a.scan()] == ["@letter"] and not any(x[0] == "click" for x in page.actions)
    assert a.submit() is True and [x[1] for x in page.actions if x[0] == "click"] == [
        "[data-qa=vacancy-response-link-top]", "[data-qa=vacancy-response-submit-popup]"]


def test_cookie_buttons_declined_never_accepted():
    from jobpipe.worker.page import COOKIE_DECLINE

    for ok in ("Reject all", "Decline", "Only necessary cookies", "Use necessary cookies only", "Отклонить все",
               "Только необходимые", "Agree to necessary", "Het noodzakelijke accepteren", "Alle ablehnen",
               "Nur notwendige Cookies akzeptieren", "Tout refuser"):
        assert COOKIE_DECLINE.search(ok), ok
    for no in ("Accept all", "Accept cookies", "Allow all", "Принять", "Agree to all", "Agree to selected",
               "Alles accepteren", "Alle akzeptieren", "Tout accepter"):
        assert not COOKIE_DECLINE.search(no), no


def test_question_reminder_at_most_every_two_hours(app_cfg, clock):
    from jobpipe.services import questions

    conn = open_db(app_cfg.paths.db_path, clock)
    assert questions.nudge_due(conn, clock) and not questions.nudge_due(conn, clock)
    clock.advance(2 * 3600 + 1)
    assert questions.nudge_due(conn, clock)


def test_paywalled_apply_links_are_never_followed():
    from jobpipe.worker.appliers import apply_link, is_paywall

    url = "https://weworkremotely.com/job-seekers/onboarding/step_3?payment_plan=wwr_pro&step3_phase=billing"
    assert is_paywall(url) and not is_paywall("https://jobs.lever.co/acme/1/apply")
    page = f'<a href="{url}">Apply for this position</a>'
    assert apply_link(page, "https://weworkremotely.com/remote-jobs/x", r"apply") is None


def test_emailed_code_is_taken_from_the_mailbox_and_entered_without_a_tap(env, app_cfg, clock, monkeypatch):
    """The code mail newer than the submit click goes straight to the worker (ADR 0031); an older
    one, or job mail without a code, is never entered."""
    from datetime import timedelta

    from jobpipe.adapters.inbox.mail import build_reply

    _conn, _q, api, notifier, _ = env
    api.heartbeat("laptop", {"captcha": "https://x/job", "state": "waiting for the owner to solve a captcha"})
    # The laptop reports the click in its own format ("...+00:00", microseconds), the mail's Date is
    # "...Z": as strings those do not order, so this is what tells a new code from a stale one.
    clicked = clock.now()
    api.heartbeat("laptop", {"captcha": "https://x/job", "state": "waiting for the e-mailed code (x)",
                             "code_since": clicked.isoformat()})
    assert "Нужен код из письма" in notifier.messages[-1]    # not silenced by the captcha alert above

    def mail(subject, body, at):
        return build_reply(from_name="Greenhouse", from_addr="noreply@greenhouse.io", to_addr="me@example.com",
                           subject=subject, body=body, in_reply_to=None, references=[], now=at)

    class Box:
        def __enter__(self):
            return self

        def __exit__(self, *exc):
            return None

        def recent_by_subject(self, phrases, since, limit=10):
            assert phrases == ["Security code", "verification code", "код подтверждения"]
            return list(reversed(mailbox))                    # newest first, as the IMAP adapter does

    stale = mail("Security code for your application to Acme", "Your security code is 11112222.",
                 clicked - timedelta(minutes=2))
    mailbox = [stale]
    monkeypatch.setattr("jobpipe.services.inbox.mailbox_factory", lambda cfg, kb: lambda: Box())
    assert api.take_code() is None                          # sent before the click: not this application's
    assert not any("найден в почте" in m for m in notifier.messages)
    clock.advance(16)
    mailbox.append(mail("Welcome to Acme", "We saved your profile for you.", clock.now()))
    assert api.take_code() is None                          # job mail without a code
    clock.advance(16)
    mailbox.append(mail("Security code for your application to Acme",
                        "Copy and paste this code into the security code field: 5652 9053 "
                        "It expires in 10 minutes.", clock.now()))
    assert api.take_code() == "56529053" and api.take_code() is None   # handed out once
    assert "Код 56529053 найден в почте" in " ".join(notifier.messages)
    # The next application's click: a new prompt searches the mailbox again (the first code once
    # blocked every later lookup).
    clock.advance(600)
    api.heartbeat("laptop", {"captcha": "https://x/job2", "state": "waiting for the e-mailed code (x)",
                             "code_since": clock.now().isoformat()})
    clock.advance(16)
    mailbox.append(mail("Security code for your application to Beta", "Your security code is 33334444.",
                        clock.now()))
    mailbox.append(b"Subject: Security code\nDate: Fri, 31 Dec 9999 23:59:59 -1200\n\nYour security code is 99998888.")
    assert api.take_code() == "33334444"                    # a mail nobody can read hides nothing


def test_a_message_without_an_id_does_not_hold_up_the_others(env):
    conn, _q, api, _notifier, _ = env
    good = {"chat_id": 1, "msg_id": 2, "text": "Hello", "username": "jane"}
    assert api.inbound([good, {"text": "no id"}, 5, {**good, "msg_id": 3}]) == {"stored": 2}
    assert conn.execute("SELECT COUNT(*) FROM tasks WHERE type = 'inbox.process'").fetchone()[0] == 1


def test_security_code_mail_is_parsed_and_stale_codes_are_left_alone(env, app_cfg, clock):
    from email.message import EmailMessage

    from jobpipe.adapters.inbox.mail import security_code
    from jobpipe.api.worker import _moment

    def mailed(body):
        msg = EmailMessage()
        msg["From"] = "Greenhouse <no-reply@us.greenhouse-mail.io>"
        msg["Subject"] = "Security code for your application to Acme"
        msg["Date"] = "Tue, 01 Dec 2026 13:32:00 +0000"
        msg.set_content(body)
        return (security_code(msg.as_bytes()) or (None, None, None))[0]

    assert mailed("Copy and paste this code into the security code field: X7k29QpA") == "X7k29QpA"
    assert mailed("Your security code is 5652 9053. It expires in 10 minutes.") == "56529053"
    assert mailed("Your security code is 5652-9053.") == "56529053"
    assert mailed("Код подтверждения: 48 21 07") == "482107"
    assert mailed("The code is valid for 24 hours.") is None
    assert mailed("We saved your profile for you.") is None
    # The same moment written three ways orders like the moments do. As strings it did not: "Z" sorts
    # after "+" and ".", so every mail looked newer than the click and the cutoff let stale codes through.
    vm, mail_ts, later = ("2026-12-01T13:32:00.000000Z", "2026-12-01T13:32:00Z", "2026-12-01T13:32:00.000001+00:00")
    assert _moment(vm) == _moment(mail_ts) < _moment(later)
    assert mail_ts >= later and _moment("not a time") is None   # as strings it did not: "Z" > "."


class HHPopup(FakePage):
    """The hh response popup as seen live on 2026-12-13: the chosen resume is a card that opens a dropdown of
    resumes (there are no radios named resumeId: the 2026-12-05 version of this double assumed them, so the code and
    its test were wrong in the same way for eight days), a warning that stays collapsed until the chosen resume is
    hidden from employers, «Добавить сопроводительное», the popup's submit. `listed=False`: one resume, the card
    opens no list; `card=False`: no card at all; `shows`: what the card shows after a pick, when it is not the pick."""

    def __init__(self, resumes, hidden, confirm=True, login=False, listed=True, card=True, shows=None):
        super().__init__('<h1>C++ dev</h1><a data-qa="vacancy-response-link-top">Откликнуться</a>'
                         '<script>{"i18n":"Резюме доставлено"}</script>')
        self.resumes, self.hidden, self.confirm, self.login = resumes, set(hidden), confirm, login
        self.listed, self.card, self.shows = listed, card, shows
        self.popup, self.chosen, self.letter_open, self.sent = False, 0, False, False

    def exists(self, selector):
        if "mainmenu_loginButton" in selector:
            return self.login
        if "link-top-again" in selector or "view-topic" in selector:
            return self.sent
        if "link-top" in selector:
            return not self.sent                 # live hh: the button is gone once responded
        if "submit-popup" in selector:
            return self.popup
        if "add-cover-letter" in selector:
            return self.popup
        if "RESPONSE_MODAL_FORM_ID" in selector:  # the card with the chosen resume
            return self.popup and self.card
        return False

    def visible(self, selector):
        if "hidden-resume-warning" in selector:
            return self.popup and self.chosen in self.hidden
        if "letter-input" in selector:
            return self.letter_open
        return self.exists(selector)

    def option_labels(self, card, option, title):
        return list(self.resumes) if self.listed else []

    def pick_option(self, card, option, title, index):
        self.chosen = index
        self.actions.append(("resume", self.resumes[index]))
        return self.shows if self.shows is not None else self.resumes[index]

    def click(self, selector):
        self.actions.append(("click", selector))
        if "link-top" in selector:
            self.popup = True
        elif "add-cover-letter" in selector:
            self.letter_open = True
        elif "submit-popup" in selector and self.chosen not in self.hidden and self.confirm:
            self.popup, self.sent = False, True
            self.page_html = "<p>Резюме доставлено</p>"


def _hh(page, title="C++ Software Engineer"):
    from jobpipe.worker.appliers import Applier

    a = Applier(load_appliers(REPO / "config.example" / "appliers.yaml").platforms["hh"], page)
    a.job_title = title
    return a


def test_hh_hidden_resume_is_replaced_by_a_visible_one_and_letter_typed():
    page = HHPopup(["Программист / Software Engineer (C++, Python)", "Data Analyst", "C++ Software Engineer"],
                   hidden={0})
    a = _hh(page)
    a.open("https://hh.kz/vacancy/1")
    a.fill([], [{"key": "@letter", "value": "Dear team"}], {})
    assert a.submit() is True
    picks = [x[1] for x in page.actions if x[0] == "resume"]
    assert picks == ["Программист / Software Engineer (C++, Python)", "C++ Software Engineer"]  # best, then visible
    assert ("fill", "[data-qa=vacancy-response-popup-form-letter-input], textarea[name=letter]", "Dear team") \
        in page.actions


def test_hh_every_resume_hidden_sends_nothing():
    from jobpipe.worker.appliers import ApplyError

    page = HHPopup(["A", "B"], hidden={0, 1})
    a = _hh(page)
    a.open("https://hh.kz/vacancy/1")
    with __import__("pytest").raises(ApplyError, match="hidden"):
        a.submit()
    assert not a.clicked and not any("submit-popup" in str(x) for x in page.actions)


def _hh_submit_error(page, title="Backend Developer"):
    from jobpipe.worker.appliers import ApplyError

    a = _hh(page, title)
    a.open("https://hh.kz/vacancy/1")
    with __import__("pytest").raises(ApplyError) as e:
        a.submit()
    assert not a.clicked and not any("submit-popup" in str(x) for x in page.actions)    # nothing went out
    return str(e.value)


def test_hh_the_resume_closest_to_the_job_is_chosen_from_the_dropdown():
    """2026-12-13: seven resumes behind a dropdown card, the preselected one a data analyst's, the job a Java backend
    one. The code looked for radios named resumeId, found none and reported «every resume is hidden» on every hh
    response since 12-05 (eight on 12-13). The resume that matches the job is chosen, whatever hh preselects."""
    page = HHPopup(["Data Analyst", "Backend Developer", "C++ Software Engineer"], hidden=set())
    a = _hh(page, "Java Backend Developer (Middle+ / Senior)")
    a.open("https://hh.kz/vacancy/1")
    assert a.submit() is True
    assert [x[1] for x in page.actions if x[0] == "resume"] == ["Backend Developer"] and a.resume == "Backend Developer"


def test_hh_a_form_without_a_resume_card_is_not_reported_as_every_resume_hidden():
    said = _hh_submit_error(HHPopup(["Backend Developer"], hidden=set(), card=False))
    assert "no resume to choose" in said and "hidden" not in said


def test_hh_a_pick_that_did_not_take_sends_nothing():
    said = _hh_submit_error(HHPopup(["Data Analyst", "Backend Developer"], hidden=set(), shows="Data Analyst"))
    assert "could not choose the resume «Backend Developer»" in said and "shows «Data Analyst»" in said


def test_hh_one_resume_without_a_list_is_used_unless_it_is_hidden():
    one = HHPopup(["Backend Developer"], hidden=set(), listed=False)
    a = _hh(one, "Backend Developer")
    a.open("https://hh.kz/vacancy/1")
    assert a.submit() is True and not [x for x in one.actions if x[0] == "resume"]      # nothing to pick
    assert "only resume is hidden" in _hh_submit_error(HHPopup(["Backend Developer"], hidden={0}, listed=False))


def test_hh_popup_still_open_is_not_a_confirmation():
    """«Резюме доставлено» inside a script (hh's translations) used to count as sent."""
    page = HHPopup(["A"], hidden=set(), confirm=False)
    a = _hh(page)
    a.open("https://hh.kz/vacancy/1")
    assert a.submit() is False


def test_hh_signed_out_calls_the_owner():
    from jobpipe.worker.sitecheck import LoginRequired

    with __import__("pytest").raises(LoginRequired):
        _hh(HHPopup(["A"], hidden=set(), login=True)).open("https://hh.kz/vacancy/1")


def test_page_rules_gone_login_cookies():
    from jobpipe.worker.sitecheck import COOKIE_DECLINE, COOKIE_SAVE, COOKIE_SETTINGS, gone, login_wall, visible_text

    assert gone(404, "") == "HTTP 404" and gone(410, "") and gone(400, "")
    assert gone(200, "Sorry, this job is no longer available.") and gone(200, "Вакансия в архиве")
    assert gone(None, "", "net::ERR_NAME_NOT_RESOLVED at https://x")
    assert gone(200, "We are hiring! Apply now.") is None and gone(403, "") is None    # 403: a refusal, not gone
    assert login_wall("https://acme.com/account/login?next=/apply", "", "", has_form=False)
    assert login_wall("https://x/jobs/1", '<input type="password">', "Sign in to apply", has_form=False)
    # a password field means an account: never an application form, even with name and e-mail around it
    assert login_wall("https://x/jobs/1", '<input type="password">', "Sign in", has_form=True)
    assert login_wall("https://www.workatastartup.com/application", '<input name="email"><input type="password">',
                      "Sign up to access the YC Application", has_form=True)       # seen 2026-12-05
    assert not login_wall("https://x/jobs/1", '<input name="email">', "Apply for this job", has_form=True)
    for ok in ("Reject All Cookies", "Only necessary", "Necessary cookies only", "Allow necessary only",
               "Принять только необходимые", "Отказаться", "Continue without accepting"):
        assert COOKIE_DECLINE.search(ok), ok
    for no in ("Accept all", "Accept", "Allow all cookies", "Принять все", "OK"):
        assert not COOKIE_DECLINE.search(no), no
    assert COOKIE_SETTINGS.search("Manage preferences") and COOKIE_SAVE.search("Save my choices")
    assert "Резюме" not in visible_text('<script>var t="Резюме доставлено"</script><p>Откликнуться</p>')


def test_greenhouse_error_redirect_is_a_closed_job():
    from jobpipe.worker.sitecheck import left_the_job

    embed = "https://job-boards.greenhouse.io/embed/job_app?for=schonfeld&token=8242761"
    board = "https://job-boards.greenhouse.io/embed/job_board?for=schonfeld&error=true"
    assert left_the_job(embed, board)                                 # seen 2026-12-13
    assert left_the_job("https://job-boards.greenhouse.io/acme/jobs/1", "https://job-boards.greenhouse.io/acme?error=true")
    assert not left_the_job(embed, embed) and not left_the_job(embed, "https://job-boards.greenhouse.io/embed/x")


def test_gone_posting_is_skipped_without_a_message(env, app_cfg, clock):
    from jobpipe.services import apply as ap

    conn, notifier, app_id = _filling_app(env, app_cfg, clock)
    ap.on_fill_result(conn, clock, app_cfg, ap.Queue(conn, clock, app_cfg.settings.queue), notifier, app_id,
                      ap.FillResult(ok=False, gone=True, error="the posting is gone (HTTP 404)"))
    assert conn.execute("SELECT state FROM applications WHERE id = ?", (app_id,)).fetchone()[0] == "withdrawn"
    assert conn.execute("SELECT j.state FROM jobs j JOIN applications a ON a.job_id = j.id WHERE a.id = ?",
                        (app_id,)).fetchone()[0] == "closed"
    assert notifier.messages == []


def test_login_wall_waits_and_tells_the_owner_once_a_day(env, app_cfg, clock):
    from jobpipe.services import apply as ap

    conn, notifier, app_id = _filling_app(env, app_cfg, clock)
    q = ap.Queue(conn, clock, app_cfg.settings.queue)
    ap.on_fill_result(conn, clock, app_cfg, q, notifier, app_id, ap.FillResult(ok=False, login=True, error="x"))
    assert conn.execute("SELECT state FROM applications WHERE id = ?", (app_id,)).fetchone()[0] == "ready"
    assert len(notifier.messages) == 1 and "войти" in notifier.messages[0]
    transition(conn, clock, "application", app_id, "filling")
    ap.on_fill_result(conn, clock, app_cfg, q, notifier, app_id, ap.FillResult(ok=False, login=True, error="x"))
    assert len(notifier.messages) == 1                                    # the same site: no second message


def _filling_app(env, app_cfg, clock):
    conn, _q, _api, notifier, _ap = env
    transition(conn, clock, "application", "app:gh:acme:1", "filling")
    return conn, notifier, "app:gh:acme:1"


def test_browser_that_does_not_start_defers_the_application_with_one_message(env, app_cfg, clock):
    from jobpipe.services import apply as ap

    conn, q, api, notifier, appliers = env
    ap.schedule(conn, clock, app_cfg, q, notifier)
    core = FakeCore(api)

    def broken(platform):
        raise ModuleNotFoundError("No module named 'playwright'")

    worker = Worker(WorkerCfg(core_url="x", token="t"), appliers, core, broken, sleep=lambda s: None)
    worker.handle(core.lease())
    assert state(conn) == "ready" and data(conn)["deferred_until"]
    assert len(notifier.messages) == 1 and "Воркер" in notifier.messages[0]


def test_dead_fill_task_puts_its_application_back(env, app_cfg, clock):
    from jobpipe.services import apply as ap

    conn, q, api, notifier, _ = env
    ap.schedule(conn, clock, app_cfg, q, notifier)
    for _ in range(app_cfg.settings.queue.max_reclaims):
        assert api.lease_once("laptop") is not None          # the worker dies each time
        clock.advance(app_cfg.settings.queue.lease_seconds + 1)
    assert api.lease_once("laptop") is None
    assert state(conn) == "ready"


def test_form_drawn_only_after_a_reload_is_found():
    from jobpipe.worker.appliers import Applier

    cfg = load_appliers(REPO / "config.example" / "appliers.yaml").platforms["greenhouse"]

    class Late(FakePage):
        def reload(self):
            self.actions.append(("reload",))
            self.page_html = FORM

    page = Late("<div id='app'>Loading…</div>")
    a = Applier(cfg, page)
    a.open("https://job-boards.greenhouse.io/acme/jobs/1")
    assert a.scan() and ("reload",) in page.actions


def test_pending_queue_approves_and_settles_unknown(env, app_cfg, clock, tmp_path):
    from jobpipe.services import apply as ap
    from jobpipe.services.app_data import ApplicationData

    conn, q, _api, _notifier, _ = env
    transition(conn, clock, "application", "app:gh:acme:1", "filling")
    transition(conn, clock, "application", "app:gh:acme:1", "awaiting_approval")
    text, btns = ap.pending_card(conn)
    assert "Ждут тебя: 1" in text and btns[0][0][1].startswith("p:ok:")
    rowid = int(btns[0][0][1].rsplit(":", 1)[1])
    assert "В конец" in ap.pending_action(conn, clock, q, "later", rowid)
    assert "очередь" in ap.pending_action(conn, clock, q, "ok", rowid)
    assert state(conn) == "submitting"
    transition(conn, clock, "application", "app:gh:acme:1", "submit_unknown")
    text, btns = ap.pending_card(conn)
    assert "подтверждения не видел" in text
    assert not any(b[1].startswith("p:shot:") for row in btns for b in row)     # no screenshot yet
    shot = tmp_path / "submit.png"
    shot.write_bytes(b"png")
    d = ApplicationData.from_json(conn.execute("SELECT data_json FROM applications").fetchone()[0])
    d.screenshots = [str(tmp_path / "gone.png"), str(shot)]
    conn.execute("UPDATE applications SET data_json = ?", (d.to_json(),))
    btns = ap.pending_card(conn)[1]
    assert ("📷 Скрин", f"p:shot:{rowid}") in btns[1]
    assert ap.pending_screenshot(conn, rowid) == str(shot)
    assert "отправленная" in ap.pending_action(conn, clock, q, "done", rowid) and state(conn) == "applied"
    assert "нет" in ap.pending_card(conn)[0]


def test_waiting_application_goes_back_once_the_kb_answers_it(env, app_cfg, clock):
    from jobpipe.services import apply as ap
    from jobpipe.services.app_data import ApplicationData

    conn, *_ = env
    transition(conn, clock, "application", "app:gh:acme:1", "filling")
    transition(conn, clock, "application", "app:gh:acme:1", "awaiting_approval")
    d = ApplicationData.from_json(conn.execute("SELECT data_json FROM applications").fetchone()[0])
    d.decision = {"route": "ask", "reasons": ["1 question(s) without an answer in the KB"]}
    d.form = {"unanswered": [{"key": "#n", "label": "What is your notice period?", "kind": "text", "required": True}]}
    conn.execute("UPDATE applications SET data_json = ?", (d.to_json(),))
    assert ap.refill_answerable(conn, clock, app_cfg, KB) == 1 and state(conn) == "ready"


def test_optional_question_left_empty_does_not_hold_the_application(env, app_cfg, clock):
    from jobpipe.services import apply as ap
    from jobpipe.services.app_data import ApplicationData

    conn, *_ = env
    transition(conn, clock, "application", "app:gh:acme:1", "filling")
    d = ApplicationData.from_json(conn.execute("SELECT data_json FROM applications").fetchone()[0])
    d.form = {"unanswered": [{"key": "#a", "label": "What is the address from which you plan on working?",
                              "kind": "text", "required": False}]}
    conn.execute("UPDATE applications SET data_json = ?", (d.to_json(),))
    assert ap.facts_for(conn, clock, app_cfg, "app:gh:acme:1").unanswered_questions == 0
    transition(conn, clock, "application", "app:gh:acme:1", "awaiting_approval")
    d.decision = {"route": "ask", "reasons": ["1 question(s) without an answer in the KB"]}
    conn.execute("UPDATE applications SET data_json = ?", (d.to_json(),))
    assert ap.refill_answerable(conn, clock, app_cfg, KB) == 1 and state(conn) == "ready"


def test_hh_response_counts_only_when_the_reloaded_vacancy_shows_it():
    """2026-12-04: ten hh responses were counted as sent and hh showed none. A confirmation text right after
    the click is not enough: the reloaded vacancy must show «Отклик другим резюме» and no «Откликнуться»."""
    page = HHPopup(["A"], hidden=set())
    a = _hh(page)
    a.open("https://hh.kz/vacancy/1")
    real_click = page.click

    def click_without_sending(selector):
        real_click(selector)
        if "submit-popup" in selector:                       # the text appears, but nothing went out
            page.sent = False
    page.click = click_without_sending
    assert a.submit() is False


def test_salary_rule_takes_the_postings_own_range_and_the_floor_only_without_one():
    """Forms outside Kazakhstan asked for the floor even where the posting published a lower range."""
    from jobpipe.services.forms import salary_answer

    pol = PolicyCfg()
    for country, posting, want in (
            ("US", None, "200,000 USD per year"),
            ("US", "", "200,000 USD per year"),
            ("DE", "€80,000 - €95,000", "95,000 EUR per year"),
            ("DE", "€80K – €95K • Offers Equity", "95,000 EUR per year"),
            ("US", "$120,000 - $175,000", "175,000 USD per year"),
            ("US", "$175K – $250K • Multiple Ranges", "250,000 USD per year"),
            ("GB", "£100,000 to £150,000.", "150,000 GBP per year"),
            ("CA", "CA$163K – CA$200K", "200,000 CAD per year"),
            ("CA", "$140,000 - $225,000 USD", "225,000 USD per year"),
            (None, "$185,000 - $260,000", "$260,000 per year"),
            ("PL", "18 000 - 24 000 PLN per month", "24,000 PLN per month"),
            ("NL", "EUR 5,000 monthly", "5,000 EUR per month"), ("DE", "€54.000 - 75.500", "75,500 EUR per year"),
            ("DE", "€51,5k–€60,5k per year", "60,500 EUR per year"), ("NL", "€4.5k monthly", "4,500 EUR per month"),
            ("JP", "¥8,000,000 - ¥12,000,000 per year", "12,000,000 JPY per year"),
            ("CN", "¥200,000–¥300,000 per year", "300,000 CNY per year"),
            (None, "JPY ¥9,000,000 per year", "9,000,000 JPY per year"),
            # not one clear amount: the owner is asked, nothing is made up
            ("NL", "€10k", None),
            ("DE", "2000–3000 EUR", None),
            ("US", "$90 per hour", None),
            ("NL", "90 000", None),
            ("US", "$120,000120,000", None),
            ("NL", "€90,000 or $100,000", None),
            ("DE", "€4.000 – €7.000", None), (None, "$3,800,000", None), ("US", "$33.00 - $39.50", None),
            ("SG", "¥200,000–¥300,000 per year", None), ("US", "USD 2M per year", None),
            ("RU", "до 1,5 млн руб в год", None), ("US", "$1.2 million a year", None),
            ("DE", "€60 - €95 per year", None),
            ("DE", "competitive", None)):
        assert salary_answer(pol, country, posting) == want, (country, posting)
    assert salary_answer(pol, "KZ", "до 1 500 000 ₸") == "до 1 500 000 ₸"          # the posting's own top
    assert salary_answer(pol, "KZ", None) is None                                # no range: the owner
    own = PolicyCfg(salary_by_country={"de": "90,000 EUR per year", "KZ": "1 KZT per year", "FR": " "})
    for country, posting, want in (
            ("DE", None, "90,000 EUR per year"), ("de", "", "90,000 EUR per year"),
            ("DE", "€60,000 - €70,000", "70,000 EUR per year"),                  # the posting's own range wins
            ("DE", "competitive", None), ("KZ", None, None),
            ("US", None, "200,000 USD per year"), (None, None, "200,000 USD per year"),
            ("FR", None, "200,000 USD per year")):
        assert salary_answer(own, country, posting) == want, (country, posting)


class Resumes(FakePage):
    """The owner's «My resumes» page (hh moves /applicant/resumes to /applicant/profile/me): `free` resumes offer
    «Поднять в поиске» (hh: once in 4 hours per resume). What a click does comes from `plan`, one word per click, "ok"
    once it runs out: "ok" turns that resume's button into a time label (seen live 2026-12-05); "check" moves the tab to
    hh's «Подтвердите, что вы не робот» page (seen live 2026-12-13: the third click at 12:40, the first at 13:00 and at
    13:31); "login" to the sign-in page; "nothing" leaves the page as it was. `start`: the page the tab opens on."""

    PROFILE = "https://almaty.hh.kz/applicant/profile/me"
    CHECK = "https://almaty.hh.kz/account/captcha?state=x"
    LOGIN = "https://hh.kz/account/login?backurl=%2Fapplicant%2Fresumes"
    FORBIDDEN = "https://almaty.hh.kz/applicant/resumes"

    def __init__(self, free=3, plan=(), start=None):
        super().__init__("")
        self.left = free
        self.plan = list(plan)
        self.where = start or self.PROFILE
        self.frame = False

    def url(self):
        return self.where

    def html(self):
        return "<title>Подтвердите, что вы не робот</title>" if self.where == self.CHECK else ""

    def exists(self, selector):
        return self.count(selector) > 0

    def count(self, selector):
        if "role-forbidden-page" in selector:            # signed out: the address stays, the page says «войдите»
            return 1 if self.where == self.FORBIDDEN else 0
        if "iframe" in selector:
            return 1 if self.frame else 0
        return self.left if "resume-update-button" in selector and self.where == self.PROFILE else 0

    def click(self, selector):
        self.actions.append(("click", selector))
        how = self.plan.pop(0) if self.plan else "ok"
        if how == "ok":
            self.left -= 1
        elif how == "check":
            self.where = self.CHECK
        elif how == "login":
            self.where = self.LOGIN
        elif how == "frame":                             # a challenge drawn over the same page, the click did nothing
            self.frame = True


def _hh_on(app_cfg, **params):
    from jobpipe.config.settings import SourceCfg, SourcesCfg

    app_cfg.sources = SourcesCfg(sources={"hh": SourceCfg(enabled=True, params={"via": "worker", **params})})


def _raise_tasks(conn):
    return conn.execute("SELECT count(*) FROM tasks WHERE type = 'hh.raise'").fetchone()[0]


def _clicks(page):
    return sum(1 for x in page.actions if x[0] == "click")


def test_hh_resumes_are_raised_when_hh_frees_them_not_once_per_utc_window(env, app_cfg, clock):
    """hh counts four hours per resume from that resume's own last raise. The old attempt (one per 4-hour UTC window,
    queued when collect reached hh) made a few minutes early raised nothing and used the window up: 2026-12-12 04:21 and
    12:31 raised 0, and 8 h 12 min passed between two real raises. Now the worker looks about every half hour."""
    from jobpipe.services.collect import queue_raise

    conn = env[0]
    _hh_on(app_cfg)
    assert queue_raise(conn, clock, app_cfg) is True
    assert queue_raise(conn, clock, app_cfg) is False             # one waits for the worker already
    assert _raise_tasks(conn) == 1
    early = Resumes(free=0)                                       # hh does not offer a raise yet
    run_next(env, early)
    assert _clicks(early) == 0
    clock.advance(15 * 60)
    assert queue_raise(conn, clock, app_cfg) is False             # the next apply tick is too soon
    clock.advance(15 * 60)
    assert queue_raise(conn, clock, app_cfg) is True              # half an hour on, looked again: nothing was used up
    free = Resumes(free=3)
    run_next(env, free)
    assert _clicks(free) == 3
    assert conn.execute("SELECT count(*) FROM side_effects WHERE kind = 'hh_raise' AND status = 'done'"
                        ).fetchone()[0] == 2


def test_the_next_look_comes_when_hh_frees_a_resume_not_half_an_hour_later(env, app_cfg, clock):
    from jobpipe.services.collect import queue_raise

    conn = env[0]
    _hh_on(app_cfg)
    assert queue_raise(conn, clock, app_cfg) is True
    run_next(env, Resumes(free=3))                                # raised now: free again in four hours
    clock.advance(3 * 3600 + 50 * 60)
    assert queue_raise(conn, clock, app_cfg) is True              # an ordinary look, ten minutes too early
    run_next(env, Resumes(free=0))
    clock.advance(15 * 60)
    assert queue_raise(conn, clock, app_cfg) is True              # due: no waiting for the 25-minute gap
    run_next(env, Resumes(free=0))
    clock.advance(15 * 60)
    assert queue_raise(conn, clock, app_cfg) is False             # asked once, the ordinary gap applies again


def test_a_sleeping_laptop_does_not_collect_a_queue_of_raise_attempts(env, app_cfg, clock):
    from jobpipe.services.collect import queue_raise

    conn = env[0]
    _hh_on(app_cfg)
    assert queue_raise(conn, clock, app_cfg) is True
    for _ in range(12):                                           # six hours of apply ticks, the worker away
        clock.advance(30 * 60)
        assert queue_raise(conn, clock, app_cfg) is False
    assert _raise_tasks(conn) == 1


def test_no_raise_for_an_unset_source_a_switch_or_a_pause(env, app_cfg, clock):
    from jobpipe.services.collect import queue_raise

    conn = env[0]
    assert queue_raise(conn, clock, app_cfg) is False            # no hh source in the config
    _hh_on(app_cfg, raise_resumes=False)
    assert queue_raise(conn, clock, app_cfg) is False            # the owner's switch
    _hh_on(app_cfg)
    control.set_flag(conn, clock, control.PAUSED, "1")
    assert queue_raise(conn, clock, app_cfg) is False            # the kill switch
    control.set_flag(conn, clock, control.PAUSED, "0")
    assert queue_raise(conn, clock, app_cfg) is True
    assert _raise_tasks(conn) == 1


def test_a_look_that_found_nothing_free_is_no_event_but_a_raise_or_an_error_is(env, app_cfg, clock):
    from jobpipe.services.collect import queue_raise

    conn = env[0]
    _hh_on(app_cfg)

    def raised_events():
        return [json.loads(r[0]) for r in conn.execute(
            "SELECT data_json FROM events WHERE entity = 'hh' AND entity_id = 'resumes' AND kind = 'raised' "
            "ORDER BY id")]

    class Down(Resumes):
        def goto(self, url):
            raise RuntimeError("hh did not load")

    for page in (Resumes(free=0), Resumes(free=2), Down()):
        assert queue_raise(conn, clock, app_cfg) is True
        run_next(env, page)
        clock.advance(30 * 60)
    got = raised_events()
    assert [(e["raised"], bool(e["error"])) for e in got] == [(2, False), (None, True)]    # the empty look left none
    statuses = [r[0] for r in conn.execute("SELECT status FROM side_effects WHERE kind = 'hh_raise' "
                                           "ORDER BY created_at")]
    assert statuses == ["done", "done", "unknown"]               # the failed look is unknown, which selfcheck ignores


def _raised_events(conn):
    return [json.loads(r[0]) for r in conn.execute(
        "SELECT data_json FROM events WHERE entity = 'hh' AND entity_id = 'resumes' AND kind = 'raised' ORDER BY id")]


def _queue_and_run(env, app_cfg, clock, page):
    from jobpipe.services.collect import queue_raise

    assert queue_raise(env[0], clock, app_cfg) is True
    return run_next(env, page)


def test_hh_check_after_a_click_stops_the_look_and_is_not_counted_as_a_raise(env, app_cfg, clock):
    """2026-12-13: hh moved the tab to «Подтвердите, что вы не робот» at the third click (12:40), at the first (13:00)
    and at the first (13:31). No buttons were left on that page, the loop took it for the end of the list and reported
    3, 1 and 1 raises: two resumes of seven were raised, the owner heard nothing (CLAUDE.md: a captcha stops the
    platform and the owner is told)."""
    from jobpipe.services.collect import RAISE_HOLD_H, queue_raise
    from jobpipe.worker.agent import RAISE_CHECK

    conn, _q, _api, notifier, _ = env
    _hh_on(app_cfg)
    page = Resumes(free=5, plan=["ok", "ok", "check"])
    _queue_and_run(env, app_cfg, clock, page)
    assert _clicks(page) == 3 and page.left == 3                  # stopped at the check: nothing was clicked again
    assert _raised_events(conn) == [{"raised": 2, "error": RAISE_CHECK}]
    assert len(notifier.messages) == 1 and "не робот" in notifier.messages[0] and "поднято: 2" in notifier.messages[0]
    assert "Ничего не обхожу" in notifier.messages[0]
    clock.advance((RAISE_HOLD_H - 1) * 3600)
    assert queue_raise(conn, clock, app_cfg) is False             # raising waits, hh is not asked again
    clock.advance(2 * 3600)
    assert queue_raise(conn, clock, app_cfg) is True              # after the hold one look tries again


def test_the_owner_hears_about_a_check_once_per_episode(env, app_cfg, clock):
    from jobpipe.services.collect import RAISE_HOLD_H

    conn, _q, _api, notifier, _ = env
    _hh_on(app_cfg)
    hold = (RAISE_HOLD_H * 3600) + 60
    _queue_and_run(env, app_cfg, clock, Resumes(free=2, plan=["check"]))
    clock.advance(hold)
    _queue_and_run(env, app_cfg, clock, Resumes(free=2, plan=["check"]))         # hh still asks: the same episode
    assert len(notifier.messages) == 1 and len(_raised_events(conn)) == 2
    clock.advance(hold)
    _queue_and_run(env, app_cfg, clock, Resumes(free=1))                          # let through: the episode is over
    clock.advance(hold)
    _queue_and_run(env, app_cfg, clock, Resumes(free=1, plan=["check"]))          # a new one is news again
    assert len(notifier.messages) == 2


def test_a_check_page_on_the_load_stops_the_look_before_any_click(env, app_cfg, clock):
    from jobpipe.worker.agent import RAISE_CHECK

    conn, _q, _api, notifier, _ = env
    _hh_on(app_cfg)
    page = Resumes(free=3, start=Resumes.CHECK)
    _queue_and_run(env, app_cfg, clock, page)
    assert _clicks(page) == 0
    assert _raised_events(conn) == [{"raised": 0, "error": RAISE_CHECK}] and len(notifier.messages) == 1


def test_a_click_hh_does_not_react_to_is_reported_and_not_repeated(env, app_cfg, clock):
    from jobpipe.services.collect import RAISE_HOLD, queue_raise

    conn, _q, _api, notifier, _ = env
    _hh_on(app_cfg)
    page = Resumes(free=3, plan=["nothing"])
    _queue_and_run(env, app_cfg, clock, page)
    assert _clicks(page) == 1 and page.left == 3                  # one click, no second try on the same page
    [event] = _raised_events(conn)
    assert event["raised"] == 0 and event["error"].startswith("hh did not react")
    assert notifier.messages == [] and not control.get_flag(conn, RAISE_HOLD, "")     # no captcha: no hold, no message
    clock.advance(30 * 60)
    assert queue_raise(conn, clock, app_cfg) is True              # the next look tries again on its own


def test_a_challenge_frame_over_the_same_page_is_a_check_too(env, app_cfg, clock):
    from jobpipe.worker.agent import RAISE_CHECK

    conn, _q, _api, notifier, _ = env
    _hh_on(app_cfg)
    page = Resumes(free=3, plan=["frame"])
    _queue_and_run(env, app_cfg, clock, page)
    assert _clicks(page) == 1
    assert _raised_events(conn) == [{"raised": 0, "error": RAISE_CHECK}] and len(notifier.messages) == 1


def test_a_sign_in_page_after_a_click_is_a_sign_in_not_a_captcha(env, app_cfg, clock):
    from jobpipe.services.collect import RAISE_HOLD

    conn, _q, _api, notifier, _ = env
    _hh_on(app_cfg)
    page = Resumes(free=3, plan=["ok", "login"])
    _queue_and_run(env, app_cfg, clock, page)
    assert _clicks(page) == 2
    [event] = _raised_events(conn)
    assert event["raised"] == 1 and event["error"].startswith("sign in to hh needed")
    assert len(notifier.messages) == 1 and "hh вышел из аккаунта" in notifier.messages[0]
    assert not control.get_flag(conn, RAISE_HOLD, "")


def test_a_signed_out_hh_is_told_once_a_day_and_again_after_a_new_sign_out(env, app_cfg, clock):
    """2026-12-15 to 22: hh had signed the worker out, /applicant/resumes kept its address and showed «Страница доступна
    соискателям», the look saw no buttons and reported «ok, 0 raised» for a week."""
    conn, _q, _api, notifier, _ = env
    _hh_on(app_cfg)

    def look(page):
        _queue_and_run(env, app_cfg, clock, page)
        clock.advance(5 * 3600)

    look(Resumes(start=Resumes.FORBIDDEN))
    assert _raised_events(conn) == [{"raised": 0, "error": "sign in to hh needed"}]
    assert conn.execute("SELECT status FROM side_effects WHERE kind = 'hh_raise'").fetchone()[0] == "done"
    for _ in range(4):                                            # 5, 10, 15 and 20 hours on: still quiet
        look(Resumes(start=Resumes.FORBIDDEN))
    assert len(notifier.messages) == 1 and "--login hh" in notifier.messages[0]
    look(Resumes(start=Resumes.FORBIDDEN))                        # 25 hours on
    assert len(notifier.messages) == 2
    look(Resumes(free=0))                                         # signed in again
    look(Resumes(start=Resumes.FORBIDDEN))
    assert len(notifier.messages) == 3


def test_hh_selectors_match_one_word_of_data_qa():
    """hh's header link today: data-qa="login mainmenu_loginButton"."""
    from jobpipe.worker.agent import HH_SIGNED_OUT

    cfg = load_appliers(REPO / "config.example" / "appliers.yaml").platforms["hh"]
    assert cfg.login_selectors == ["[data-qa~=mainmenu_loginButton]"]
    assert "[data-qa~=mainmenu_loginButton]" in HH_SIGNED_OUT


def test_a_server_error_on_a_heartbeat_is_an_http_error_not_bad_json():
    import httpx

    from jobpipe.worker.agent import Core

    core = Core(WorkerCfg(core_url="http://vm", token="t"), client=httpx.Client(
        base_url="http://vm", transport=httpx.MockTransport(
            lambda r: httpx.Response(500, text="500 Internal Server Error"))))
    with pytest.raises(httpx.HTTPStatusError):
        core.heartbeat({})


@pytest.mark.parametrize("answers, outcome", [([None, {"paused": True}], True), ([None, None, {}], False),
                                              ([None, None, None], "error")])
def test_the_pause_check_before_a_click_is_asked_again_and_never_assumed(answers, outcome):
    import httpx

    left = list(answers)

    class Core:
        def heartbeat(self, info):
            a = left.pop(0)
            if a is None:
                raise httpx.ReadTimeout("busy")
            return a

    w = Worker(WorkerCfg(core_url="http://x", token="t"), {}, Core(), lambda p: None, sleep=lambda s: None)
    if outcome == "error":
        with pytest.raises(httpx.ReadTimeout):
            w._paused_now()
    else:
        assert w._paused_now() is outcome


@pytest.mark.parametrize("after, url, outcome", [
    ("<p>Success</p><p>Your application was successfully submitted.</p>", "https://jobs.ashbyhq.com/x/1/application",
     "confirmed"),                                                                  # Ashby, seen live
    ('<form><span class="helper-text--error">This field is required.</span><button type=submit>Submit</button></form>',
     "https://job-boards.greenhouse.io/acme/jobs/1", "form_error"),
    ("<p>Please complete the verification challenge</p>", "https://job-boards.greenhouse.io/acme/jobs/1", "captcha"),
    ('<div class="error-banner">✱ There was an error verifying your application. Please try again.</div>',
     "https://job-boards.greenhouse.io/acme/jobs/1", "captcha_refused"),            # Lever's hCaptcha token refused
    ('<h1>Sign up to access the YC Application</h1><form><input name=email><input type="password" name=pw>'
     "<button>Sign up</button></form>", "https://job-boards.greenhouse.io/acme/jobs/1", "login"),   # HN -> YC, live
    ("<h1>Too many requests</h1>", "https://job-boards.greenhouse.io/acme/jobs/1", "blocked"),
    ("<h1>Current openings at Acme</h1><p>137 jobs</p>", "https://job-boards.greenhouse.io/acme",
     "gone"),                                                                       # Greenhouse closed job, seen live
    ("<p>Submitting…</p>", "https://job-boards.greenhouse.io/acme/jobs/1", "unknown"),
])
def test_submit_outcome_by_platform_signs(after, url, outcome):
    from jobpipe.worker.appliers import Applier

    cfg = load_appliers(REPO / "config.example" / "appliers.yaml").platforms[
        "ashby" if "ashby" in url else "greenhouse"]

    class After(FakePage):
        def url(self):
            return url

    page = After(after)
    a = Applier(cfg, page)
    a._opened_url = "https://job-boards.greenhouse.io/acme/jobs/1" if "greenhouse" in url else url
    assert a.outcome("https://before") == outcome


def test_blocked_site_waits_a_day_and_tells_the_owner_once(env, app_cfg, clock):
    from jobpipe.services import apply as ap

    conn, notifier, app_id = _filling_app(env, app_cfg, clock)
    q = ap.Queue(conn, clock, app_cfg.settings.queue)
    ap.on_fill_result(conn, clock, app_cfg, q, notifier, app_id,
                      ap.FillResult(ok=False, blocked=True, error="the site refuses us (HTTP 429)"))
    assert state(conn) == "ready" and data(conn)["deferred_until"]
    transition(conn, clock, "application", app_id, "filling")
    ap.on_fill_result(conn, clock, app_cfg, q, notifier, app_id, ap.FillResult(ok=False, blocked=True, error="x"))
    assert len(notifier.messages) == 1 and "Обходить не буду" in notifier.messages[0]


def test_a_sign_up_page_after_the_click_is_a_login_wall_not_unknown(env, app_cfg, clock):
    """Hacker News -> YC: the typed e-mail opened «Sign up to access the YC Application». Four applications ended
    as «clicked, not confirmed» (2026-12-12). Nothing went out and the worker never creates an account."""
    conn, q, _api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, FakePage(FORM))
    wall = ('<h1>Sign up to access the YC Application</h1><form><input name=email><input type="password" '
            "name=pw><button type=submit>Sign up</button></form>")
    assert run_next(env, FakePage(FORM, confirm_html=wall))["outcome"] == "login"
    assert state(conn) == "ready" and data(conn)["login_retries"] == 1 and data(conn)["deferred_until"]
    assert len(notifier.messages) == 1 and "войти" in notifier.messages[0]


def test_the_sign_in_message_names_the_page_that_asks_not_the_job_site(env, app_cfg, clock):
    conn, notifier, app_id = _filling_app(env, app_cfg, clock)
    q = ap.Queue(conn, clock, app_cfg.settings.queue)
    ap.on_fill_result(conn, clock, app_cfg, q, notifier, app_id,
                      ap.FillResult(ok=False, login=True, error="sign in needed on www.ycombinator.com"))
    assert "войти на www.ycombinator.com в браузере воркера" in notifier.messages[0]
    assert "greenhouse" not in notifier.messages[0]
    assert control.get_flag(conn, "login.noted.www.ycombinator.com")        # one note a day per wall, not per job site


def test_a_host_that_refused_three_times_is_left_alone_for_a_day(env, app_cfg, clock):
    """himalayas answered 18 applications in a row with 403 (2026-12-11): each waited a day on its own, the next
    one went right back. CLAUDE.md: a refusal stops the platform."""
    conn, q, _api, notifier, _ = env
    host = "job-boards.greenhouse.io"
    ap._note_refusal(conn, clock, host)
    ap._note_refusal(conn, clock, host)
    assert not ap.host_paused(conn, clock, host)                            # one or two are often a hiccup
    assert ap._note_refusal(conn, clock, host) == 3 and ap.host_paused(conn, clock, host)
    assert ap.schedule(conn, clock, app_cfg, q, notifier) == [] and state(conn) == "ready"
    assert not ap.host_paused(conn, clock, "boards.greenhouse.io")          # only that host
    clock.advance(25 * 3600)
    assert not ap.host_paused(conn, clock, host)
    assert ap._note_refusal(conn, clock, host) == 1                         # a new day starts a new count
    assert ap.schedule(conn, clock, app_cfg, q, notifier) == ["app:gh:acme:1"]


def fail_in_a_row(conn, clock, n):
    for i in range(n):
        create_entity(conn, clock, "job", f"s:{i}", columns={"source": "x", "kind": "ats", "company": f"C{i}",
                                                             "title": "Dev", "url": f"https://x.example/{i}"})
        create_entity(conn, clock, "application", f"app:s:{i}", data={"platform": "greenhouse"},
                      columns={"job_id": f"s:{i}", "idempotency_key": f"s{i}"})
        for to in ("tailoring", "ready", "filling", "apply_failed"):
            transition(conn, clock, "application", f"app:s:{i}", to, actor="worker",
                       data={"error": "captcha or bot check"} if to == "apply_failed" else None)


def test_nothing_new_goes_to_a_site_where_everything_fails_the_same_way(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    fail_in_a_row(conn, clock, app_cfg.policy.pause_site_after_failures)
    assert ap.schedule(conn, clock, app_cfg, q, notifier) == [] == ap.schedule(conn, clock, app_cfg, q, notifier)
    ours = conn.execute("SELECT state FROM applications WHERE id = 'app:gh:acme:1'").fetchone()[0]
    assert ours == "ready" and len(notifier.messages) == 1 and "⏸ greenhouse: 5 заявок" in notifier.messages[0]
    # the wait is over: one application is the test, the others go after its result
    create_entity(conn, clock, "job", "s:new", columns={"source": "x", "kind": "ats", "company": "New", "title": "Dev",
                                                        "url": "https://boards.greenhouse.io/new/jobs/9"})
    create_entity(conn, clock, "application", "app:s:new",
                  data={"platform": "greenhouse", "approved_cv": True, "artifacts": {"pdf": "x"}},
                  columns={"job_id": "s:new", "idempotency_key": "snew"})
    for to in ("tailoring", "ready"):
        transition(conn, clock, "application", "app:s:new", to)
    clock.advance(25 * 3600)
    app_cfg.policy.company_caps = {}
    [first] = ap.schedule(conn, clock, app_cfg, q, notifier)
    assert ap.schedule(conn, clock, app_cfg, q, notifier) == []
    transition(conn, clock, "application", first, "submitting")
    assert ap.schedule(conn, clock, app_cfg, q, notifier) == []
    transition(conn, clock, "application", first, "applied", actor="worker")
    [second] = ap.schedule(conn, clock, app_cfg, q, notifier)
    assert {first, second} == {"app:gh:acme:1", "app:s:new"}


def test_the_site_pause_can_be_switched_off(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    fail_in_a_row(conn, clock, 9)
    app_cfg.policy.pause_site_after_failures = None
    assert ap.schedule(conn, clock, app_cfg, q, notifier) == ["app:gh:acme:1"]


@pytest.mark.parametrize("links, manual", [([], True), (["https://acme.example/apply"], False), (None, False)])
def test_a_telegram_post_without_a_link_goes_straight_to_the_owner(env, app_cfg, clock, links, manual):
    conn, q, _api, notifier, _ = env
    extra = {} if links is None else {"extra": {"links": links}}
    conn.execute("UPDATE jobs SET url = 'https://t.me/ch/5', source = 'telegram', data_json = ?", (json.dumps(extra),))
    sent = ap.schedule(conn, clock, app_cfg, q, notifier)
    if not manual:
        assert sent == ["app:gh:acme:1"] and state(conn) == "filling"
        return
    assert sent == [] and state(conn) == "apply_failed" and data(conn)["owner_manual"] and notifier.messages == []
    assert conn.execute("SELECT COUNT(*) FROM tasks").fetchone()[0] == 0
    assert [r["url"] for r in ap.pending_rows(conn)] == ["https://t.me/ch/5"]    # listed by /pending
    assert ap.requeue_failed(conn, clock, app_cfg, force=True) == 0


def test_refused_fills_count_toward_the_host_pause(env, app_cfg, clock):
    conn, notifier, app_id = _filling_app(env, app_cfg, clock)
    q = ap.Queue(conn, clock, app_cfg.settings.queue)
    for i in range(3):
        if i:
            transition(conn, clock, "application", app_id, "filling")
        assert not ap.host_paused(conn, clock, "job-boards.greenhouse.io")
        ap.on_fill_result(conn, clock, app_cfg, q, notifier, app_id,
                          ap.FillResult(ok=False, blocked=True, error="the site refuses us (HTTP 403)"))
    assert ap.host_paused(conn, clock, "job-boards.greenhouse.io")
    assert len(notifier.messages) == 1                                       # still one message a day


def test_form_hash_ignores_optional_fields_and_regenerated_ids():
    """46 submits were sent back as 'form changed' on 2026-12-04: an optional field answered meanwhile, or
    React ids regenerated on the second load. Only required questions (by label) and their values count."""
    from jobpipe.worker.scan import scan_form

    first = resolve(scan_form(FORM), KB, PolicyCfg(), job_country="NL", cv_path="artifact:a:tex", letter="Hi")
    renamed = FORM.replace('id="first_name"', 'id="input-17"').replace('for="first_name"', 'for="input-17"')
    again = resolve(scan_form(renamed), KB, PolicyCfg(), job_country="NL", cv_path="artifact:a:tex", letter="Hi")
    assert first.manifest_hash() == again.manifest_hash()
    more = FORM.replace("</form>", '<label for="q_new">Favourite colour *</label>'
                                    '<input id="q_new" name="q_new" required></form>')
    changed = resolve(scan_form(more), KB, PolicyCfg(), job_country="NL", cv_path="artifact:a:tex", letter="Hi")
    assert changed.manifest_hash() != first.manifest_hash()                  # a new required question counts


def test_hh_chats_are_read_into_the_inbox(env, app_cfg, clock):
    from jobpipe.services.collect import Collector

    conn, _q, api, notifier, _ = env

    class Chats(FakePage):
        def __init__(self):
            super().__init__("")
            self.at = ""

        def goto(self, url):
            self.at = url

        def exists(self, selector):
            return False

        def eval_json(self, script):
            if "chatik-open-chat" in script:
                return ["111", "222"]
            if self.at.endswith("/222"):                          # hh's own tips chat: no vacancy
                return {"company": "Только польза для вас", "vacancy": False, "messages": [{"id": "9", "text": "x"}]}
            return {"company": "Acme", "vacancy": True, "messages": [
                {"id": "1", "author": "", "text": "Без сопроводительного письма", "out": True},
                {"id": "2", "author": "Диана", "text": "Сколько лет опыта на C++?", "out": False}]}

    Collector(conn, clock, app_cfg, None, notifier)._queue_web_scan("hh", {"queries": ["c++"], "areas": ["kz"]},
                                                                    "2026-12-05T00:00:00Z")
    core = FakeCore(api)
    worker = Worker(WorkerCfg(core_url="x", token="t"), load_appliers(REPO / "config.example" / "appliers.yaml")
                    .platforms, core, lambda p: Chats(), sleep=lambda s: None)
    for _ in range(5):
        task = core.lease()
        if task is None:
            break
        if task["type"] == "hh.chats":
            worker.handle(task)
            break
    rows = conn.execute("SELECT channel, direction, body FROM messages ORDER BY ext_id").fetchall()
    assert [(r[0], r[1]) for r in rows] == [("hh", "in")]             # the employer's; the owner's own are not
    assert "C++" in rows[0][2]


def test_consent_answered_in_words_ticks_the_box():
    from jobpipe.worker.page import is_negative

    assert not is_negative("I've read it 👍") and not is_negative("Yes") and is_negative("No")


def test_ashby_date_picker_is_scanned_and_answered_from_the_notice_answer():
    """OpenAI's 'When can you start a new role?' is an Ashby date picker the scan did not see: 6 forms were
    refused on 2026-12-05. Its input has no id or name; the date comes from the owner's notice answer."""
    from datetime import date

    from jobpipe.services.forms import start_date_from
    from jobpipe.worker.scan import scan_form

    html = ('<form><div data-field-path="3f4e"><label class="_required_f7cvd_91" for="3f4e">When can you start a new '
            'role?</label><div class="react-datepicker-wrapper"><input type="text" placeholder="Pick date..." '
            'class="ashby-application-form-input-date" required value=""></div></div></form>')
    [f] = scan_form(html)
    assert (f.kind, f.key, f.required) == ("date", '[data-field-path="3f4e"] input', True)
    assert start_date_from("Two weeks after signing the offer.", today=date(2026, 12, 5)) == "12/19/2026"
    assert start_date_from("1 month", today=date(2026, 12, 5)) == "01/04/2027"
    # 2026-12-05 is a Saturday: "immediately" means the next Monday
    assert start_date_from("Immediately. I have no notice period.", today=date(2026, 12, 5)) == "12/07/2026"
    assert start_date_from("Depends on the offer") is None
    day = date(2026, 12, 24)
    assert start_date_from("Tomorrow", today=day) == start_date_from("завтра", today=day) == "12/25/2026"
    for text in ("2027-01-25", "25.01.2027", "01/25/2027"):
        assert start_date_from(text, today=day) == "01/25/2027"
    assert start_date_from("2020-01-01", today=day) is None and start_date_from("31.02.2027", today=day) is None
    res = resolve([f], KB, PolicyCfg(), job_country="US")
    assert res.answers and re.match(r"\d\d/\d\d/\d{4}$", res.answers[0].value)


def test_core_read_calls_survive_a_vm_restart(monkeypatch):
    import httpx

    from jobpipe.worker.agent import Core, WorkerCfg

    calls = []

    def handler(request):
        calls.append(1)
        if len(calls) < 3:
            raise httpx.ReadError("connection reset")
        return httpx.Response(200, json={"answers": [], "unanswered": [], "hash": "h"})

    monkeypatch.setattr("time.sleep", lambda s: None)
    core = Core(WorkerCfg(core_url="http://vm", token="t"),
                client=httpx.Client(base_url="http://vm", transport=httpx.MockTransport(handler)))
    assert core.resolve("app:1", [])["hash"] == "h" and len(calls) == 3


def test_submit_is_never_pressed_off_the_application_page():
    """Stripe, 2026-12-05: a cookie link left the job page; the submit selector then matched the newsletter's
    «Continue» on the cookie settings page. The worker now presses submit only on the page it scanned."""
    from jobpipe.worker.appliers import Applier, ApplyError

    cfg = load_appliers(REPO / "config.example" / "appliers.yaml").platforms["generic"]

    class Moved(FakePage):
        def __init__(self):
            super().__init__(FORM)
            self.here = "https://stripe.com/jobs/1"

        def url(self):
            return self.here

        def exists(self, selector):
            return "submit" in selector or super().exists(selector)     # the newsletter's button is there

    page = Moved()
    a = Applier(cfg, page)
    a.open("https://stripe.com/jobs/1")
    a.scan()
    page.here = "https://stripe.com/cookie-settings"
    page.page_html = ('<h1>Cookie settings</h1><form><input name="email" placeholder="Enter work email">'
                      '<button type="submit">Continue</button></form>')
    with pytest.raises(ApplyError, match="not on the application form"):
        a.submit()
    assert not any(x[0] == "click" for x in page.actions)


def test_an_account_page_that_asks_for_a_sign_in_is_a_login_wall_not_a_failure():
    """jobicy.com, 2026-12-13: the apply link led to /my-profile, «Sign in or create an account to continue» (an e-mail
    field and no password, so login_wall() missed it): 26 failed applications in a day, one message each. It is the
    owner's missing sign-in: one 🔑 a day per site. Both signs are needed, so a «Sign in» link in a page header on
    some other page (cookie settings) stays an ordinary failure."""
    from jobpipe.worker.appliers import Applier, ApplyError, LoginRequired
    from jobpipe.worker.sitecheck import sign_in_instead

    wall = "Welcome. Sign in or create an account to continue. Email address Continue"
    assert sign_in_instead("https://jobs.example.test/my-profile", wall)
    assert not sign_in_instead("https://jobs.example.test/cookie-settings", wall)          # no account URL
    assert not sign_in_instead("https://jobs.example.test/my-profile", "Your saved jobs")    # no sign-in words

    cfg = load_appliers(REPO / "config.example" / "appliers.yaml").platforms["generic"]

    class Moved(FakePage):
        def __init__(self):
            super().__init__(FORM)
            self.here = "https://jobs.example.test/job/1"

        def url(self):
            return self.here

        def exists(self, selector):
            return "submit" in selector or super().exists(selector)     # a button is there, on any page

    for path, error in (("/my-profile", LoginRequired), ("/cookie-settings", ApplyError)):
        page = Moved()
        a = Applier(cfg, page)
        a.open("https://jobs.example.test/job/1")
        a.scan()
        page.here = "https://jobs.example.test" + path
        page.page_html = ('<header><a href="/login">Sign in</a></header><h1>Welcome</h1>'
                          '<p>Sign in or create an account to continue.</p><input name="email" placeholder="Email '
                          'address"><button type="submit">Continue</button>')
        with pytest.raises(error) as raised:
            a.submit()
        assert isinstance(raised.value, LoginRequired) == (path == "/my-profile")
        if path == "/my-profile":
            assert "sign in needed on jobs.example.test" in str(raised.value)
        assert not any(x[0] == "click" for x in page.actions)


def test_changed_form_with_new_question_goes_to_the_question_queue_not_a_card(env, app_cfg, clock):
    # Seen live 2026-12-05: a form changed by a new required question ("When can you start?") came back
    # as an Approve card the owner could not act on. The question goes to the queue; no card.
    from jobpipe.services.app_data import ApplicationData

    conn, q, _api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, FakePage(FORM))
    extra = ('<div><label for="q_pet">What is the name of your first pet? *</label>'
             '<input type="text" id="q_pet" name="answers[7]" required></div>')
    page = FakePage(FORM.replace("</form>", extra + "</form>"))
    data = ApplicationData.from_json(conn.execute("SELECT data_json FROM applications").fetchone()[0])
    data.changed_refills = 1                        # the quiet refill is used up
    conn.execute("UPDATE applications SET data_json = ?", (data.to_json(),))
    sent = len(notifier.messages)
    assert run_next(env, page)["outcome"] == "changed" and state(conn) == "awaiting_approval"
    assert not any("Форма изменилась" in m for m in notifier.messages[sent:])
    assert conn.execute("SELECT COUNT(*) FROM questions WHERE label LIKE '%first pet%'").fetchone()[0] == 1


def test_arbeitnow_job_on_a_company_page_goes_to_the_greenhouse_form():
    # Seen live 2026-12-05: arbeitnow -> optiver.com/...?gh_jid=8693151002, the form in a frame behind
    # a cookie banner. The board token is arbeitnow's company slug.
    from jobpipe.worker.appliers import greenhouse_embed

    opened = "https://www.arbeitnow.co.uk/jobs/companies/optiverus/software-engineer-build-platform-london-76366"
    now = "https://www.optiver.com/join-us/jobs/technology/london/x/?gh_jid=8693151002&utm_source=arbeitnow.co.uk"
    assert greenhouse_embed(opened, now) == ("https://job-boards.greenhouse.io/embed/job_app?for=optiverus"
                                             "&token=8693151002")
    assert greenhouse_embed(opened, "https://www.optiver.com/join-us/jobs/x/") is None
    assert greenhouse_embed("https://example.com/job/1", now) is None


def test_owner_answer_wins_when_a_profile_rule_does_not_fit_the_options():
    # Seen live 2026-12-05: "Do you have 8+ years of experience in a ... customer facing role?" (Yes/No)
    # matched the years-of-experience rule ("12"), which fit no option, and the owner's saved "No" was
    # never used.
    label = "Do you have 8+ years of experience in a technical, customer facing role?"
    f = FormField(key="#q", label=label, kind="combobox", required=True, options=["Yes", "No"])
    kb2 = KB.model_copy(update={"answers": [*KB.answers, kbmod.Answer(
        topic="form", question_patterns=[r"^do\s+you\s+have\s+8\+\s+years\s+of\s+experience\s+in\s+a\s+technical"],
        answer="No")]})
    res = resolve([f], kb2, PolicyCfg(), job_country="US")
    assert [a.value for a in res.answers] == ["No"] and not res.unanswered


def test_first_and_last_name_is_the_full_name_and_pronouns_text_declines():
    # Seen live 2026-12-05 (Sentry, Ashby): "First and Last Name" got the surname only, and a free-text
    # "Pronouns" field held the application.
    from jobpipe.services.derive import derive

    res = resolve([FormField(key="#n", label="First and Last Name", kind="text", required=True)], KB, PolicyCfg(),
                  job_country="US")
    assert [a.value for a in res.answers] == [KB.profile.name]
    # the question queue answers it by rule (derive), no owner needed
    assert derive("Pronouns", "text", [], KB, PolicyCfg()) == "Prefer not to say"


def test_german_name_and_phone_labels_come_from_the_profile():
    # 2026-12-14 (ANGEHEUERT): «Vor- und Nachname» and «Telefonnummer» went to the owner as questions.
    fields = [FormField(key=f"#{n}", label=label, kind="text", required=True) for n, label in
              enumerate(["Vor- und Nachname", "Telefonnummer", "Vorname", "Nachname"])]
    got = [a.value for a in resolve(fields, KB, PolicyCfg(), job_country="DE").answers]
    first, _, last = KB.profile.name.partition(" ")
    assert got == [KB.profile.name, KB.profile.phone, first, last]


def test_dutch_and_french_name_and_phone_labels_come_from_the_profile():
    # 2026-12-14 (Benchmark on Recruitee): «Volledige naam» and «Telefoonnummer» were left unanswered.
    labels = ["Volledige naam", "Telefoonnummer", "Voornaam", "Achternaam", "Prénom", "Nom de famille", "Téléphone"]
    got = [a.value for a in resolve([FormField(key=f"#{n}", label=label, kind="text", required=True)
                                     for n, label in enumerate(labels)], KB, PolicyCfg(), job_country="NL").answers]
    first, _, last = KB.profile.name.partition(" ")
    assert got == [KB.profile.name, KB.profile.phone, first, last, first, last, KB.profile.phone]


def test_years_of_something_in_particular_are_not_the_total():
    # Keyrock was told 3 years of Rust, Tokio, AWS and HFT, the owner's years of work (2026-12-05).
    def got(label, options=()):
        kind = "radio" if options else "text"
        res = resolve([FormField(key="#y", label=label, kind=kind, required=True, options=list(options))], KB,
                      PolicyCfg(), job_country="US")
        return [a.value for a in res.answers]

    total = got("How many years of experience do you have?")
    assert total and got("Total years of professional software engineering experience") == total
    assert got("Сколько лет опыта работы у вас?") == total
    for label in ("How many years with AWS do you have?", "How many years of Java experience do you have?",
                  "How many years with Rust do you have (production level)?",
                  "Years of experience in backend development"):
        assert got(label) == [], label

    yn = ("Yes", "No")
    assert got("Do you have experience with C++?", yn) == ["Yes"]
    assert got("Do you have experience with C++ or Python?", yn) == ["Yes"]
    for label in ("Do you have experience with Python and Rust?", "Do you have experience with C++ and Tokio?",
                  "Do you have 5+ years of experience with Python?"):
        assert got(label, yn) == [], label


def test_number_fields_take_digits_and_only_in_the_answers_own_currency():
    from jobpipe.worker.scan import scan_form

    # 13 applications failed on 2026-12-13: «200,000 USD per year» typed into <input type=number> left it empty.
    policy = PolicyCfg(sensitive_answers={"compensation": "salary_rule"}, salary_floor_usd_year=200000,
                       salary_market_countries=[])

    def got(label, country):
        res = resolve([FormField(key="#s", label=label, kind="number", required=True)], KB, policy, job_country=country)
        return [a.value for a in res.answers]

    assert got("What are your salary expectations?", "US") == ["200000"]
    assert got("Desired annual salary (USD)", "DE") == ["200000"]
    assert got("Expected monthly salary, USD", "DE") == ["16667"]
    for label, country in (("What are your salary expectations?", "DE"), ("Salary expectations (EUR)", "US"),
                           ("Annual salary in the local currency", "US"), ("Hourly rate expectation", "US")):
        assert got(label, country) == [], label
    years = resolve([FormField(key="#y", label="Years of experience", kind="number", required=True)], KB, PolicyCfg(),
                    job_country="DE")
    assert years.answers and years.answers[0].value.isdigit()
    fields = scan_form('<label for="s">Salary expectation</label><input id="s" type="number" required>')
    assert [f.kind for f in fields] == ["number"]


def test_a_number_field_takes_the_postings_amount_in_the_postings_currency():
    policy = PolicyCfg(sensitive_answers={"compensation": "salary_rule"}, salary_market_countries=[])

    def got(label, kind="number", posting="€80,000 - €95,000"):
        res = resolve([FormField(key="#s", label=label, kind=kind, required=True)], KB, policy, job_country="DE",
                      posting_salary=posting)
        return [(a.value, a.source) for a in res.answers]

    assert got("Salary expectations", "text") == [("95,000 EUR per year", "posting")]
    assert got("Salary expectations") == got("Annual salary (EUR)") == [("95000", "posting")]
    assert got("Monthly salary, EUR") == [("7917", "posting")]
    for label in ("Expected salary in USD", "Hourly rate, salary"):
        assert got(label) == [], label
    assert got("Annual salary", posting="EUR 5,000 monthly") == []


def test_what_the_owner_earns_now_is_never_the_rules_number():
    policy = PolicyCfg(sensitive_answers={"compensation": "salary_rule"})
    for label in ("What is your current salary?", "Current total compensation", "Ваша текущая зарплата",
                  "What is your salary currently?", "Your compensation at the moment"):
        res = resolve([FormField(key="#s", label=label, kind="text", required=True)], KB, policy, job_country="US")
        assert res.answers == [] and res.unanswered, label
    wanted = FormField(key="#s", label="What salary are you currently looking for?", kind="text", required=True)
    assert resolve([wanted], KB, policy, job_country="US").answers


def test_german_uploads_take_the_cv_and_the_letter():
    fields = [FormField(key="#a", label="Lebenslauf", kind="file", required=True),
              FormField(key="#b", label="Anschreiben", kind="file", required=True)]
    res = resolve(fields, KB, PolicyCfg(), job_country="DE", cv_path="artifact:x:pdf", letter="Hello")
    assert [(a.key, a.source) for a in res.answers] == [("#a", "cv"), ("#b", "letter")]


def test_notice_period_in_months_is_a_number():
    kb2 = KB.model_copy(update={"answers": [kbmod.Answer(topic="notice_period", question_patterns=["notice period"],
                                                         answer="Immediately. I have no notice period.")]})
    f = FormField(key="#n", label="Notice Period (months)", kind="text", required=True)
    res = resolve([f], kb2, PolicyCfg(sensitive_answers={"notice_period": "preapproved"}), job_country="US")
    assert [a.value for a in res.answers] == ["0"]


def test_failed_applications_go_back_once_a_day_from_six(env, app_cfg, clock):
    # The owner, 2026-12-06: every failed application back to the worker each morning at 06:00 Almaty.
    conn, q, _api, notifier, _ = env
    ap.schedule(conn, clock, app_cfg, q, notifier)
    t = q.lease("w")
    transition(conn, clock, "application", "app:gh:acme:1", "apply_failed", expected="filling")
    q.complete(t.id)
    app_cfg.settings.timezone = "Asia/Almaty"
    clock.set(datetime(2026, 11, 26, 0, 30, tzinfo=UTC))            # 05:30 in Almaty: not yet
    assert ap.requeue_failed(conn, clock, app_cfg) == 0 and state(conn) == "apply_failed"
    clock.set(datetime(2026, 11, 26, 1, 5, tzinfo=UTC))             # 06:05
    assert ap.requeue_failed(conn, clock, app_cfg) == 1 and state(conn) == "filling"
    assert q.lease("w").payload["app_id"] == "app:gh:acme:1"
    transition(conn, clock, "application", "app:gh:acme:1", "apply_failed", expected="filling")
    assert ap.requeue_failed(conn, clock, app_cfg) == 0             # once a day


def test_a_second_requeue_in_a_day_still_creates_a_fill_task(env, app_cfg, clock):
    """2026-12-06: requeue_failed ran twice in a day; the second enqueue reused the first one's idempotency key,
    got the finished task back and created none: 47 applications sat in `filling` for 6 days."""
    conn, q, _api, notifier, _ = env
    ap.schedule(conn, clock, app_cfg, q, notifier)
    q.complete(q.lease("w").id)
    transition(conn, clock, "application", "app:gh:acme:1", "apply_failed", expected="filling")
    app_cfg.settings.timezone = "Asia/Almaty"
    clock.set(datetime(2026, 11, 26, 1, 5, tzinfo=UTC))
    assert ap.requeue_failed(conn, clock, app_cfg) == 1
    q.complete(q.lease("w").id)                                       # the first requeue's fill ran and failed again
    transition(conn, clock, "application", "app:gh:acme:1", "apply_failed", expected="filling")
    assert ap.requeue_failed(conn, clock, app_cfg, force=True) == 1   # the same day
    again = q.lease("w")
    assert again is not None and again.payload["app_id"] == "app:gh:acme:1"


def test_a_filling_application_without_a_fill_task_goes_back_to_ready(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    transition(conn, clock, "application", "app:gh:acme:1", "filling", expected="ready")     # no task exists
    assert ap.heal_lost_fills(conn, clock) == 0 and state(conn) == "filling"                 # young: may be en route
    clock.advance(31 * 60)
    assert ap.schedule(conn, clock, app_cfg, q, notifier) == ["app:gh:acme:1"]              # healed, filled again
    assert state(conn) == "filling" and q.lease("w").payload["app_id"] == "app:gh:acme:1"
    healed = conn.execute("SELECT data_json FROM events WHERE entity_id = 'app:gh:acme:1' AND to_state = 'ready' "
                          "ORDER BY id DESC LIMIT 1").fetchone()[0]
    assert "fill task lost" in healed


def _submitting_ghost(env, clock, *, task_after_entering):
    """An application in `submitting` with the reservation planned and a submit task of this attempt that is
    already finished: before it entered `submitting` (never handed to the worker) or after (result lost)."""
    conn, q, *_ = env
    d = ap._app_data(conn, "app:gh:acme:1")
    d.submit_attempt = 1
    ap._save(conn, "app:gh:acme:1", d)
    q.enqueue("apply.submit", {"app_id": "app:gh:acme:1"}, idempotency_key="submit:app:gh:acme:1:1")

    def finish():
        q.complete(q.lease("w", ["apply.submit"]).id)

    if not task_after_entering:
        finish()
        clock.advance(600)
    transition(conn, clock, "application", "app:gh:acme:1", "filling", expected="ready")
    transition(conn, clock, "application", "app:gh:acme:1", "submitting", expected="filling")
    control.SideEffects(conn, clock).plan("apply:acme:gh:acme:1", "submit", {"app_id": "app:gh:acme:1"})
    if task_after_entering:
        clock.advance(60)
        finish()


def test_a_submitting_ghost_never_handed_to_the_worker_is_reset(env, app_cfg, clock):
    """2026-12-12: two applications sat in `submitting` with no submit task (jobicy 152574 since 22:40, an
    arbeitnow one since 01:32), invisible in /pending. The task of this attempt finished before they entered
    `submitting`: it is an earlier attempt's, so the worker never got this one and nothing went out."""
    conn, _q, _api, notifier, _ = env
    _submitting_ghost(env, clock, task_after_entering=False)
    assert ap.heal_lost_submits(conn, clock, app_cfg, notifier) == 0 and state(conn) == "submitting"   # young
    clock.advance(31 * 60)
    assert ap.heal_lost_submits(conn, clock, app_cfg, notifier) == 1
    assert state(conn) == "apply_failed" and control.SideEffects(conn, clock).status("apply:acme:gh:acme:1") is None
    assert notifier.messages == []                                          # nothing to tell: it never went out


def test_a_submitting_ghost_whose_task_ran_is_unknown_not_reset(env, app_cfg, clock):
    conn, _q, _api, notifier, _ = env
    app_cfg.policy.interrupted_submits = "ask"
    _submitting_ghost(env, clock, task_after_entering=True)
    clock.advance(31 * 60)
    assert ap.heal_lost_submits(conn, clock, app_cfg, notifier) == 1
    assert state(conn) == "submit_unknown"                                  # the click may have happened
    assert control.SideEffects(conn, clock).status("apply:acme:gh:acme:1") == "unknown"
    assert "Воркер пропал" in notifier.messages[-1]


def test_a_submit_waiting_in_the_queue_is_not_a_ghost(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, FakePage(FORM))                                           # fill -> submitting, task pending
    clock.advance(3 * 3600)
    assert ap.heal_lost_submits(conn, clock, app_cfg, notifier) == 0 and state(conn) == "submitting"


def test_a_filling_application_with_a_live_task_is_left_alone(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    ap.schedule(conn, clock, app_cfg, q, notifier)                                           # filling, task pending
    clock.advance(3 * 3600)                                                                   # a long backlog
    assert ap.heal_lost_fills(conn, clock) == 0 and state(conn) == "filling"


def test_captcha_with_nobody_at_the_laptop_does_not_hold_the_tab(env, app_cfg, clock, monkeypatch):
    # 2026-12-06 at night: every tab waited for an owner who was asleep. Away: no owner wait, the
    # application is deferred at once and the tab takes the next task.
    from jobpipe.worker import system

    monkeypatch.setattr(system, "idle_seconds", lambda: 3600.0)
    conn, q, _api, notifier, _ = env
    ap.schedule(conn, clock, app_cfg, q, notifier)
    page = FakePage(FORM, captcha=True)
    run_next(env, page)
    assert state(conn) == "ready" and not any(a[0] == "show" for a in page.actions)


class ChallengeAfterClick(FakePage):
    """Lever-like: the click itself shows a challenge, and the site takes the form once the owner has passed it."""

    def __init__(self, html):
        super().__init__(html)
        self.up, self.window = False, []

    def click(self, selector):
        self.actions.append(("click", selector))
        if "submit" in selector:
            self.up = True

    def html(self):
        return ('<div class="h-captcha"></div>' if self.up else "") + self.page_html

    def challenge_visible(self):
        return self.up

    def show(self):
        self.window.append("show")

    def hide(self):
        self.window.append("hide")

    def pass_it(self):
        self.up, self.page_html = False, CONFIRM


def _submit_with_owner(env, page, passes_on=None, **cfg):
    """The queued submit, with an owner who passes the challenge on his `passes_on`-th look (one look every 10 s)."""
    _conn, _q, api, _notifier, appliers = env
    looks = []

    def sleep(seconds):
        if page.up and seconds == 10:
            looks.append(seconds)
            if passes_on and len(looks) == passes_on:
                page.pass_it()

    core = FakeCore(api)
    worker = Worker(WorkerCfg(core_url="x", token="t", **cfg), appliers, core, lambda p: page, sleep=sleep)
    task = core.lease()
    assert task, "a submit task was expected"
    return worker.handle(task), looks


def _event(conn, to_state):
    row = conn.execute("SELECT data_json FROM events WHERE entity_id = 'app:gh:acme:1' AND to_state = ? "
                       "ORDER BY id DESC LIMIT 1", (to_state,)).fetchone()
    return json.loads(row[0] or "{}")


def _queued_submit(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    control.set_flag(conn, clock, "dry_run.greenhouse", "0")
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, FakePage(FORM))                               # the fill; the submit waits in the queue


def test_a_challenge_after_the_click_waits_for_the_owner_who_passes_it(env, app_cfg, clock):
    """Lever (Palantir 3 of 3) and arbeitnow: the click brought hCaptcha up, the window stayed off the screen and the
    application failed at once with «nothing went out», the owner at the laptop or not (ADR 0036)."""
    conn, _q, _api, notifier, _ = env
    _queued_submit(env, app_cfg, clock)
    page = ChallengeAfterClick(FORM)
    out, looks = _submit_with_owner(env, page, passes_on=3)
    assert out["outcome"] == "applied" and state(conn) == "applied"
    assert page.window == ["show", "hide"] and len(looks) == 3
    assert any("Капча после «Отправить» (hCaptcha)" in m for m in notifier.messages)
    assert _event(conn, "applied")["captcha_kind"] == "hcaptcha"           # which captcha it was is on record


def test_a_challenge_nobody_passes_sends_nothing_and_says_which_captcha(env, app_cfg, clock):
    conn, _q, _api, notifier, _ = env
    _queued_submit(env, app_cfg, clock)
    page = ChallengeAfterClick(FORM)
    out, looks = _submit_with_owner(env, page, captcha_wait_s=30)
    assert out["outcome"] == "failed" and state(conn) == "apply_failed"
    assert page.window == ["show", "hide"] and len(looks) == 3
    assert control.SideEffects(conn, clock).status("apply:acme:gh:acme:1") is None     # nothing went out
    failed = _event(conn, "apply_failed")
    assert failed["captcha"] is True and failed["captcha_kind"] == "hcaptcha" and "after the click" in failed["error"]
    assert any("Капча (hCaptcha), ничего не ушло" in m for m in notifier.messages)


def test_a_challenge_after_the_click_with_nobody_at_the_laptop_fails_at_once(env, app_cfg, clock, monkeypatch):
    from jobpipe.worker import system

    monkeypatch.setattr(system, "idle_seconds", lambda: 3600.0)           # at night: the tab is not held
    conn, _q, _api, _notifier, _ = env
    _queued_submit(env, app_cfg, clock)
    page = ChallengeAfterClick(FORM)
    out, looks = _submit_with_owner(env, page, passes_on=1)
    assert out["outcome"] == "failed" and state(conn) == "apply_failed"
    assert page.window == [] and looks == [] and _event(conn, "apply_failed")["captcha_kind"] == "hcaptcha"


def test_a_captcha_before_the_click_records_which_one(env, app_cfg, clock):
    conn, q, _api, notifier, _ = env
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, FakePage(FORM, captcha=True))                          # nobody passes it: retried in 30 minutes
    assert state(conn) == "ready"
    assert _event(conn, "ready")["captcha"] is True and _event(conn, "ready")["captcha_kind"] == "recaptcha"


def test_a_fill_the_captcha_stopped_names_the_captcha_in_the_message(env, app_cfg, clock):
    conn, notifier, app_id = _filling_app(env, app_cfg, clock)
    q = ap.Queue(conn, clock, app_cfg.settings.queue)
    result = ap.FillResult(ok=False, captcha=True, captcha_kind="turnstile", error="captcha or bot check")
    for _ in range(ap.CAPTCHA_RETRIES):
        ap.on_fill_result(conn, clock, app_cfg, q, notifier, app_id, result)
        transition(conn, clock, "application", app_id, "filling")
    ap.on_fill_result(conn, clock, app_cfg, q, notifier, app_id, result)
    assert state(conn) == "apply_failed"
    assert notifier.messages[-1].startswith("🧩 Капча/проверка (Cloudflare Turnstile): ")
    assert _event(conn, "apply_failed")["captcha_kind"] == "turnstile"
    transition(conn, clock, "application", app_id, "filling")                # the morning requeue, a day later
    clock.advance(24 * 3600 + 60)
    ap.on_fill_result(conn, clock, app_cfg, q, notifier, app_id, ap.FillResult(ok=False, captcha=True, error="x"))
    assert notifier.messages[-1].startswith("🧩 Капча/проверка: ")            # no kind known: no brackets


def test_the_alert_after_the_click_is_its_own_message_and_names_the_captcha(env):
    _conn, _q, api, notifier, _ = env
    api.heartbeat("laptop", {"captcha": "https://x/job", "captcha_kind": "recaptcha",
                             "state": "waiting for the owner to solve a captcha"})
    assert "(Google reCAPTCHA)" in notifier.messages[-1] and "Воркер упёрся" in notifier.messages[-1]
    after = {"captcha": "https://x/job", "captcha_kind": "hcaptcha",
             "state": "waiting for the owner to solve a captcha (hcaptcha, after the click)"}
    api.heartbeat("laptop", after)                  # the same job: the fill's alert does not silence this one
    assert "после «Отправить» (hCaptcha)" in notifier.messages[-1] and "Воркер упёрся" not in notifier.messages[-1]
    count = len(notifier.messages)
    api.heartbeat("laptop", after)
    assert len(notifier.messages) == count                                   # and it is said once


def test_the_log_line_says_which_captcha_it_was():
    from jobpipe.worker.agent import outcome_text

    assert outcome_text({"clicked": False, "captcha": True, "captcha_kind": "hcaptcha", "error": "x"}) == \
        "not sent captcha:hcaptcha [x]"
    assert outcome_text({"clicked": True, "confirmed": True, "captcha_kind": "recaptcha"}) == \
        "confirmed captcha:recaptcha"                                        # met, and the owner passed it
    assert outcome_text({"ok": False, "captcha": True, "error": "bot check"}) == "failed captcha [bot check]"


# Lever, as on the live Palantir form (2026-12-13): every form carries the oversize message, hidden by the stylesheet
# until a file is too big, and a refused hCaptcha token brings the form back with this banner.
LEVER_OVERSIZE = ('<span class="resume-upload-oversize"><p class="error-message">File exceeds the maximum upload '
                  "size of <b>100MB</b>. Please try a smaller size.</p></span>")
LEVER_REFUSED = ('<div class="error-banner">✱ There was an error verifying your application. Please try again.</div>'
                 '<script src="https://js.hcaptcha.com/1/secure-api.js?host=jobs.lever.co"></script>')


# The field Lever's script fills with the hCaptcha token: the click only asks for one, the form is posted when it comes.
LEVER_GATE = '<div id="h-captcha"></div><input type="hidden" id="hcaptchaResponseInput" name="h-captcha-response">'


class LeverPage(FakePage):
    """What the browser shows differs from the markup: the stylesheet hides the oversize message."""

    def __init__(self, html, confirm_html=CONFIRM, oversize_shown=False):
        super().__init__(html, confirm_html)
        self.oversize_shown, self.window = oversize_shown, []
        self.token = None                   # the live value of the token field; None: the page has no such field

    def eval_json(self, script):
        return self.token

    def visible_text(self):
        from jobpipe.worker.sitecheck import visible_text

        return visible_text(self.page_html if self.oversize_shown else self.page_html.replace(LEVER_OVERSIZE, ""))

    def show(self):
        self.window.append("show")

    def hide(self):
        self.window.append("hide")


def test_form_errors_are_the_ones_a_person_can_read():
    from jobpipe.worker.appliers import Applier

    cfg = load_appliers(REPO / "config.example" / "appliers.yaml").platforms["greenhouse"]
    # in the markup, not on the screen: not an error
    assert Applier(cfg, LeverPage(FORM + LEVER_OVERSIZE)).form_errors() == []
    # a file really too big: the browser shows the message, and it is reported
    big = Applier(cfg, LeverPage(FORM + LEVER_OVERSIZE, oversize_shown=True))
    assert big.form_errors() == ["File exceeds the maximum upload size of"]
    # entities and a stylesheet that upper-cases the text do not hide a real error
    page = FakePage(FORM + '<div class="error">Enter a valid e-mail &amp; try again</div>')
    assert Applier(cfg, page).form_errors() == ["Enter a valid e-mail & try again"]
    page.visible_text = lambda: "ENTER A VALID E-MAIL & TRY AGAIN"
    assert Applier(cfg, page).form_errors() == ["Enter a valid e-mail & try again"]
    # the page text could not be read: the markup is all there is
    page.visible_text = lambda: ""
    assert Applier(cfg, page).form_errors() == ["Enter a valid e-mail & try again"]


def test_a_refused_captcha_token_is_a_bot_check_not_a_file_size_error():
    """Palantir on Lever, 2026-12-05, 06 and 13: «File exceeds the maximum upload size of» was reported for a 20 KB CV
    that the form had taken («Success!»). The message is hidden markup in every Lever form; the real refusal was the
    site rejecting the token of its hCaptcha, and there is no challenge on the screen to wait for."""
    from jobpipe.worker.appliers import Applier, ApplyError

    cfg = load_appliers(REPO / "config.example" / "appliers.yaml").platforms["greenhouse"]
    page = LeverPage(FORM, confirm_html=FORM + LEVER_OVERSIZE + LEVER_REFUSED)
    a = Applier(cfg, page)
    asked = []
    a.owner_solves = lambda poll: asked.append(poll) or False
    with pytest.raises(ApplyError) as refused:
        a.submit()
    why = str(refused.value)
    assert "captcha or bot check after the click (hcaptcha)" in why and "error verifying your application" in why
    assert "File exceeds" not in why
    assert a.rejected and a.captcha_kind == "hcaptcha" and not asked and page.window == []


def test_a_refused_token_with_the_owner_at_the_laptop_fails_at_once_and_says_hcaptcha(env, app_cfg, clock):
    conn, _q, _api, notifier, _ = env
    _queued_submit(env, app_cfg, clock)
    page = LeverPage(FORM, confirm_html=FORM + LEVER_OVERSIZE + LEVER_REFUSED)
    out = run_next(env, page)                                   # idle_seconds() is 0 in the tests: the owner is here
    assert out["outcome"] == "failed" and state(conn) == "apply_failed" and page.window == []
    assert control.SideEffects(conn, clock).status("apply:acme:gh:acme:1") is None          # nothing went out
    failed = _event(conn, "apply_failed")
    assert failed["captcha"] is True and failed["captcha_kind"] == "hcaptcha"
    assert "File exceeds" not in failed["error"] and "error verifying your application" in failed["error"]
    assert any("Капча (hCaptcha), ничего не ушло" in m for m in notifier.messages)
    assert not any("File exceeds" in m for m in notifier.messages)


def test_a_click_that_leaves_the_form_as_it_was_and_the_token_empty_sent_nothing():
    """Palantir, 2026-12-13: two forms stayed as they were after the click (the CV still attached, no banner, no
    challenge). Lever posts the form only when its hCaptcha hands over a token; the empty token field proves it
    did not. Before, the hidden oversize text made that look like a refusal, and without it the outcome would have
    been «clicked, cannot confirm» for a form that was never posted."""
    from jobpipe.worker.appliers import Applier, ApplyError

    cfg = load_appliers(REPO / "config.example" / "appliers.yaml").platforms["greenhouse"]
    same = FORM + LEVER_GATE + LEVER_OVERSIZE

    page = LeverPage(same, confirm_html=same)
    page.token = ""
    a = Applier(cfg, page)
    with pytest.raises(ApplyError, match="gave no token") as held:
        a.submit()
    assert "(hcaptcha)" in str(held.value) and "File exceeds" not in str(held.value)
    assert a.rejected and a.captcha_kind == "hcaptcha"

    token = LeverPage(same, confirm_html=same)
    token.token = "P1_a-token-is-there"            # it may be on its way to the server: the outcome stays unknown
    assert Applier(cfg, token).submit() is False
    nofield = LeverPage(same, confirm_html=same)    # no such field on the page (another site, or it moved on)
    assert Applier(cfg, nofield).submit() is False


def test_a_silent_click_on_a_gated_form_is_apply_failed_not_an_unknown_submit(env, app_cfg, clock):
    conn, _q, _api, notifier, _ = env
    _queued_submit(env, app_cfg, clock)
    same = FORM + LEVER_GATE + LEVER_OVERSIZE
    page = LeverPage(same, confirm_html=same)
    page.token = ""
    out = run_next(env, page)
    assert out["outcome"] == "failed" and state(conn) == "apply_failed"
    assert control.SideEffects(conn, clock).status("apply:acme:gh:acme:1") is None          # nothing went out
    assert _event(conn, "apply_failed")["captcha_kind"] == "hcaptcha"
    assert any("Капча (hCaptcha), ничего не ушло" in m for m in notifier.messages)
    assert not any("подтверждения не видно" in m for m in notifier.messages)


def test_company_cap_stops_applications_once_the_slots_are_used(env, app_cfg, clock):
    # OpenAI refuses a 6th application within 180 days (seen 2026-12-06): policy.company_caps.
    conn, _q, _api, _notifier, _ = env
    app_cfg.policy.company_caps = {"acme": {"max": 1, "days": 180}}
    assert ap.cap_allows(conn, clock, app_cfg, "app:gh:acme:1")
    conn.execute("UPDATE applications SET state = 'applied'")              # its one slot is used
    create_entity(conn, clock, "job", "gh:acme:2", columns={"source": "greenhouse", "kind": "ats",
                                                            "company": "Acme", "title": "C++ Engineer",
                                                            "url": "https://x/2"})
    create_entity(conn, clock, "application", "app:gh:acme:2", columns={"job_id": "gh:acme:2",
                                                                        "idempotency_key": "k2"})
    assert not ap.cap_allows(conn, clock, app_cfg, "app:gh:acme:2")


def test_company_cap_counts_a_cyrillic_name_and_gives_the_slot_to_the_better_score(env, app_cfg, clock):
    # 2026-12-14: SQLite lower() keeps Cyrillic, so «Яндекс» never matched «яндекс»: every such draft was
    # withdrawn. And the best score goes first, not the oldest.
    conn, _q, _api, _notifier, _ = env
    app_cfg.policy.company_caps = {"default": {"max": 1, "days": 180}}
    for n, score in ((1, 61), (2, 90)):
        create_entity(conn, clock, "job", f"hh:{n}", columns={
            "source": "hh", "kind": "aggregator", "company": "Яндекс", "title": "C++ Engineer",
            "url": f"https://hh.kz/vacancy/{n}"}, data={"label": {"score": score}})
        create_entity(conn, clock, "application", f"app:hh:{n}",
                      columns={"job_id": f"hh:{n}", "idempotency_key": f"ya{n}"})
    assert ap.cap_allows(conn, clock, app_cfg, "app:hh:2")
    assert not ap.cap_allows(conn, clock, app_cfg, "app:hh:1")


def test_skipped_ready_applications_do_not_block_the_rest(env, app_cfg, clock):
    # 2026-12-06: the first 20 ready ones were all capped or deferred and nothing was scheduled.
    conn, q, _api, notifier, _ = env
    data = json.loads(conn.execute("SELECT data_json FROM applications").fetchone()[0])
    for i in range(3):
        create_entity(conn, clock, "job", f"gh:acme:{i + 10}", columns={
            "source": "greenhouse", "kind": "ats", "company": "Acme", "title": "C++ Engineer",
            "url": f"https://boards.greenhouse.io/acme/jobs/{i + 10}"})
        d = dict(data, deferred_until="2999-01-01T00:00:00Z")
        create_entity(conn, clock, "application", f"app:gh:acme:{i + 10}",
                      columns={"job_id": f"gh:acme:{i + 10}", "idempotency_key": f"k{i}",
                               "data_json": json.dumps(d)})
        for st in ("tailoring", "ready"):
            transition(conn, clock, "application", f"app:gh:acme:{i + 10}", st)
    conn.execute("UPDATE applications SET updated_at = '2000-01-01' WHERE id != 'app:gh:acme:1'")
    assert ap.schedule(conn, clock, app_cfg, q, notifier, limit=2) == ["app:gh:acme:1"]


def test_company_application_limit_page_is_a_refusal_not_unknown():
    from jobpipe.worker.sitecheck import LIMIT_TEXT

    assert LIMIT_TEXT.search("Thank you for considering Ramp! You have reached your application limit.")
    assert LIMIT_TEXT.search("Candidates may not apply more than 5 times in any 180 day span.")
    assert not LIMIT_TEXT.search("Thank you for applying!")


def test_three_tries_then_the_owner_decides(env, app_cfg, clock):
    # The owner, 2026-12-06: three tries per application; then «Подал сам» or «Не подавать» in /pending.
    conn, q, _api, notifier, _ = env
    app_cfg.settings.timezone = "UTC"
    ap.schedule(conn, clock, app_cfg, q, notifier)
    for day in range(3):
        t = q.lease("w")
        q.complete(t.id)
        transition(conn, clock, "application", "app:gh:acme:1", "apply_failed", expected="filling")
        clock.set(datetime(2026, 11, 27 + day, 7, 0, tzinfo=UTC))
        back = ap.requeue_failed(conn, clock, app_cfg)
        assert back == (1 if day < 2 else 0)
    assert state(conn) == "apply_failed"
    text, btns = ap.pending_card(conn)
    assert "Три попытки" in text and btns[0][0][1].startswith("p:mdone:")
    rowid = int(btns[0][0][1].rsplit(":", 1)[1])
    assert "поданная тобой" in ap.pending_action(conn, clock, q, "mdone", rowid)
    assert state(conn) == "applied"


def test_employment_block_comes_from_the_kb_roles():
    # 2026-12-07: "#company-name-0" got an LLM sentence and "#start-date-year-0" the notice period.
    jobs = sorted((r for r in KB.roles if r.kind == "job"), key=lambda r: r.start, reverse=True)
    if not jobs:
        pytest.skip("example KB has no jobs")
    j = jobs[0]
    fields = [FormField(key="#company-name-0", label="Company name", kind="text", required=True),
              FormField(key="#start-date-year-0", label="Start date year", kind="text", required=True),
              FormField(key="#start-date-month-0", label="Start date month", kind="combobox", required=True,
                        options=["January", "February", "March", "April", "May", "June", "July", "August",
                                 "September", "October", "November", "December"])]
    got = {a.key: a.value for a in resolve(fields, KB, PolicyCfg(), job_country="US").answers}
    assert got["#company-name-0"] == j.employer and got["#start-date-year-0"] == j.start[:4]
    if "-" in j.start:
        assert got["#start-date-month-0"] in fields[2].options


def test_every_company_has_the_default_cap(app_cfg):
    app_cfg.policy.company_caps = {"openai": {"max": 5, "days": 180}, "default": {"max": 5, "days": 180}}
    assert ap.company_cap(app_cfg, "Supabase") == {"max": 5, "days": 180}
    assert ap.company_cap(app_cfg, "") is None


def _lost_browser():
    """What Playwright raises when Edge goes away under a task (laptop standby, a closed window)."""
    return type("TargetClosedError", (Exception,), {})(
        'Page.goto: Target page, context or browser has been closed\nCall log:\n  - navigating to "https://x"')


class BrowserGone(FakePage):
    def goto(self, url):
        raise _lost_browser()

    def screenshot(self, path):
        raise _lost_browser()


def test_a_browser_lost_during_the_fill_is_put_back_not_counted_as_a_failure(env, app_cfg, clock):
    """2026-12-13: the laptop went in and out of standby; every fill that was running ended as a failed
    application, and its Playwright trace was sent to the owner (16 browser and connection errors in 30 minutes)."""
    conn, q, _api, notifier, _ = env
    ap.schedule(conn, clock, app_cfg, q, notifier)
    run_next(env, BrowserGone(FORM))
    assert state(conn) == "ready" and data(conn)["deferred_until"]          # for a later try, no failed application
    told = [m for m in notifier.messages if "закрылся посреди задачи" in m]
    assert len(told) == 1 and "Call log" not in told[0] and "Traceback" not in told[0]


def test_a_browser_lost_before_the_click_sends_nothing_and_is_tried_again(env, app_cfg, clock):
    conn, _q, _api, notifier, _ = env
    _queued_submit(env, app_cfg, clock)
    run_next(env, BrowserGone(FORM))                                        # the queued submit finds no browser
    assert state(conn) == "ready"
    assert not any("Отправлено" in m or "Нажал" in m for m in notifier.messages)


def test_a_timeout_is_recorded_in_one_line_and_is_not_a_message(env, app_cfg, clock):
    """ADR 0038: an ordinary failure is no longer a message (69 of them on 2026-12-13, each with a screenshot); it is
    an `apply_failed` event with a one-line error, and it comes in the daily summary."""
    from jobpipe.services import failures

    conn, q, _api, notifier, _ = env
    ap.schedule(conn, clock, app_cfg, q, notifier)

    class Slow(FakePage):
        def goto(self, url):
            raise _playwright_timeout('Page.goto: Timeout 30000ms exceeded.\nCall log:\n  - navigating to "https://x"')

    before = len(notifier.messages)
    run_next(env, Slow(FORM))
    assert state(conn) == "apply_failed"
    error = _event(conn, "apply_failed")["error"]
    assert error == "TimeoutError: Page.goto: Timeout 30000ms exceeded."                 # no «Call log», one line
    assert not any("Не удалось заполнить" in m or "Не отправлено" in m for m in notifier.messages[before:])
    text = failures.summary(conn, failures.window_start(conn, clock))
    assert "таймаут на странице: 1" in text and "Call log" not in text


def test_a_submit_that_failed_before_the_click_sends_nothing_and_a_captcha_is_told_once_a_day(env, app_cfg, clock):
    """The same rule on the submit side (ADR 0038): the failure is an event, a captcha is one message per site a day."""
    conn, notifier, app_id = _filling_app(env, app_cfg, clock)

    def submit(result):
        if state(conn) == "apply_failed":                       # the next day's requeue fills it again first
            transition(conn, clock, "application", app_id, "filling")
        transition(conn, clock, "application", app_id, "submitting")
        return ap.on_submit_result(conn, clock, app_cfg, None, notifier, app_id, result)

    before = len(notifier.messages)
    assert submit(ap.SubmitResult(error="submit selector not found: #submit_app")) == "failed"
    assert state(conn) == "apply_failed" and len(notifier.messages) == before
    assert _event(conn, "apply_failed")["error"] == "submit selector not found: #submit_app"
    captcha = ap.SubmitResult(captcha=True, captcha_kind="hcaptcha", error="captcha or bot check")
    assert submit(captcha) == "failed" and submit(captcha) == "failed"
    told = [m for m in notifier.messages[before:] if "🧩 Капча (hCaptcha), ничего не ушло" in m]
    assert len(told) == 1 and "придут в дайджесте" in told[0]


def test_a_failed_application_sends_nothing_and_a_captcha_is_told_once_a_day_per_site(env, app_cfg, clock):
    conn, notifier, app_id = _filling_app(env, app_cfg, clock)
    q = ap.Queue(conn, clock, app_cfg.settings.queue)
    before = len(notifier.messages)
    ap.on_fill_result(conn, clock, app_cfg, q, notifier, app_id, ap.FillResult(ok=False, error="the form was refused"))
    assert state(conn) == "apply_failed" and len(notifier.messages) == before            # not a word, not a screenshot

    captcha = ap.FillResult(ok=False, captcha=True, captcha_kind="hcaptcha", error="captcha or bot check")

    def gives_up_on(app: str) -> None:
        for _ in range(ap.CAPTCHA_RETRIES + 1):                    # quiet retries first, then the failure itself
            transition(conn, clock, "application", app, "filling")
            ap.on_fill_result(conn, clock, app_cfg, q, notifier, app, captcha)
            if conn.execute("SELECT state FROM applications WHERE id = ?", (app,)).fetchone()[0] == "apply_failed":
                return
        raise AssertionError("the application never failed")

    def told() -> list[str]:
        return [m for m in notifier.messages[before:] if "🧩 Капча/проверка (hCaptcha)" in m]

    gives_up_on(app_id)
    gives_up_on(app_id)                                            # the same site on the same day: no second message
    assert len(told()) == 1 and "придут в дайджесте" in told()[0]
    create_entity(conn, clock, "job", "lv:acme:1", columns={"source": "lever", "kind": "ats", "company": "Acme",
                                                            "title": "C++ Engineer",
                                                            "url": "https://jobs.lever.co/acme/1"})
    create_entity(conn, clock, "application", "app:lv:acme:1", columns={"job_id": "lv:acme:1", "idempotency_key": "lv"})
    for s in ("tailoring", "ready"):
        transition(conn, clock, "application", "app:lv:acme:1", s)
    gives_up_on("app:lv:acme:1")                                   # another site: it is told at once
    assert len(told()) == 2
    clock.advance(24 * 3600 + 60)
    gives_up_on(app_id)                                            # a day later the first site is told again
    assert len(told()) == 3


def test_hh_translations_are_not_a_code_prompt_and_its_picture_captcha_is_a_captcha():
    # 2026-12-14: every unconfirmed hh response waited for an e-mail code that did not exist.
    from jobpipe.worker.appliers import Applier
    from jobpipe.worker.sitecheck import CAPTCHA_TEXT

    cfg = load_appliers(REPO / "config.example" / "appliers.yaml").platforms["hh"]
    page = FakePage('<script>{"e":"Неправильный код подтверждения"}</script><p>Откликнуться</p>')
    assert not Applier(cfg, page).asks_for_code()
    assert Applier(cfg, FakePage("<p>Введите код подтверждения</p>")).asks_for_code()
    assert CAPTCHA_TEXT.search("Чтобы подтвердить, что вы не робот,\xa0введите текст с картинки:")


def test_the_signed_in_profile_opens_only_the_sites_that_need_a_sign_in():
    from jobpipe.worker.agent import profile_of

    cfg = load_appliers(REPO / "config.example" / "appliers.yaml").platforms
    assert profile_of(cfg["generic"], "generic", "https://www.linkedin.com/jobs/view/1") == "generic"
    assert profile_of(cfg["generic"], "generic", "https://career.habr.com/vacancies/1") == "generic"
    assert profile_of(cfg["generic"], "generic", "https://www.arbeitnow.com/jobs/companies/a/b") == "web"
    assert profile_of(cfg["generic"], "generic", "https://notlinkedin.com/x") == "web"
    assert profile_of(cfg["hh"], "hh", "https://hh.kz/vacancy/1") == "hh"
