"""Applying (S4, ADR 0007/0016): the VM side of the browser worker.

  ready (+ approved CV) --schedule--> filling --fill result--> decide_apply():
      submit    -> side-effect key reserved -> submitting --submit result--> applied | submit_unknown | apply_failed
      ask       -> awaiting_approval (card: screenshot, answers, reasons) --Approve--> submitting
      dry_run   -> awaiting_approval with a dry-run report --OK--> ready
      defer     -> ready (cap reached or paused; tried again later)
      block     -> withdrawn (already applied / truth gate)
  A submit that finds a different form than the approved one (manifest hash) goes back to awaiting_approval.

The worker never decides: it scans, fills what the VM resolved, screenshots and clicks only when told.
Every submit reserves `apply:<company>:<job id>` in side_effects first (at most once, ADR 0014).
"""
from __future__ import annotations

import contextlib
import json
import logging
import re
import sqlite3
from datetime import timedelta
from pathlib import Path
from urllib.parse import urlsplit
from zoneinfo import ZoneInfo

from pydantic import BaseModel, Field

from ..clock import Clock, iso
from ..config.settings import AppConfig
from ..domain.errors import StaleState
from ..ports.notifier import Notifier
from . import app_data, control, email_apply, failures
from .app_data import ApplicationData
from .events import record_event, transition
from .forms import FormField, Resolution, resolve
from .kb import KnowledgeBase
from .policy import ApplyFacts, Decision, Route, decide_apply
from .queue import Queue
from .text import norm_company

log = logging.getLogger(__name__)
FILL, SUBMIT = "apply.fill", "apply.submit"
CAPTCHA_RETRIES, CAPTCHA_RETRY_MIN = 3, 30     # unsolved captcha: retry later, then give up with a note
# The worker's `captcha_kind` (worker/sitecheck.py) as a name for a message.
CAPTCHA_NAMES = {"hcaptcha": "hCaptcha", "recaptcha": "Google reCAPTCHA", "turnstile": "Cloudflare Turnstile",
                 "cloudflare": "Cloudflare", "smartcaptcha": "Yandex SmartCaptcha", "arkose": "Arkose",
                 "geetest": "GeeTest", "datadome": "DataDome", "perimeterx": "PerimeterX"}


def captcha_name(kind: str | None) -> str:
    """A captcha's name for a message, empty when the worker could not tell («unknown») or sent none."""
    return CAPTCHA_NAMES.get(kind or "", "")


def _captcha_label(r) -> str:
    name = captcha_name(r.captcha_kind)
    return f" ({name})" if name else ""


def _captcha_data(r) -> dict:
    """The kind of captcha a worker result met, for the event row (which platforms throw which, and how often)."""
    return {"captcha_kind": r.captcha_kind} if r.captcha_kind else {}


class FillResult(BaseModel):
    ok: bool
    error: str | None = None
    captcha: bool = False
    captcha_kind: str | None = None         # which check it was: hcaptcha, recaptcha, turnstile, ... (worker)
    gone: bool = False                    # the posting is closed/expired/404: skipped without a message
    login: bool = False                     # the site wants the owner signed in
    blocked: bool = False                   # the service refuses us (403/429, rate limit, spam filter)
    infra: bool = False                     # the worker could not start its browser: retried later
    manifest_hash: str | None = None
    screenshot: str | None = None          # path on the VM after upload


class SubmitResult(BaseModel):
    clicked: bool = False                   # the submit button was pressed
    confirmed: bool = False                 # a confirmation page/text was seen afterwards
    changed: bool = False                   # the form differs from the approved manifest: not clicked
    error: str | None = None
    captcha: bool = False                   # a challenge stopped it (the owner away, or he did not pass it in time)
    captcha_kind: str | None = None         # which check was met, also when the owner passed it
    gone: bool = False
    login: bool = False
    blocked: bool = False
    infra: bool = False
    screenshot: str | None = None
    new_fields: list[FormField] = Field(default_factory=list)


def _on(host: str, *domains: str) -> bool:
    """host is one of the domains or a subdomain of one: exact labels, never a substring (CodeQL)."""
    return any(host == d or host.endswith("." + d) for d in domains)


def platform_of(url: str, source: str | None = None) -> str | None:
    try:
        host = (urlsplit(url or "").hostname or "").lower()
    except ValueError:                                   # "https://[broken": one bad link must not stop a list
        host = ""
    if _on(host, "greenhouse.io"):
        return "greenhouse"
    if _on(host, "jobs.lever.co"):
        return "lever"
    if _on(host, "ashbyhq.com"):
        return "ashby"
    if _on(host, "hh.kz", "hh.ru"):
        return "hh"
    if source in {"greenhouse", "lever", "ashby"}:
        return source
    # Any other site: the worker follows the page's "Apply" link to the employer's form in the
    # owner's logged-in browser (profiles/generic) and fills whatever form it finds there.
    return "generic" if host else None


def form_url(job) -> str:
    """Where the worker opens the form. Greenhouse jobs often point at the employer's careers page
    (coinbase.com/careers/...?gh_jid=...), which embeds the form and can be slow or blocked: open
    Greenhouse's own hosted form instead."""
    url = job["url"]
    if job["source"] == "greenhouse":
        board, _, jid = job["id"].split(":", 1)[-1].partition(":")
        if board and jid.isdigit():
            # The embed form, not /<board>/jobs/<id>: boards with their own careers site redirect that
            # page to it (elastic, optiver: "no form fields found", 28 failed on 2026-12-05); the embed
            # always serves the form itself.
            return f"https://job-boards.greenhouse.io/embed/job_app?for={board}&token={jid}"
    return url


def policy_level(cfg: AppConfig) -> str:
    return cfg.policy.autonomy.get("apply", "L1")


def _app_data(conn, app_id) -> ApplicationData:
    return app_data.load(conn, app_id)


def _save(conn, app_id, data: ApplicationData) -> None:
    app_data.save(conn, app_id, data)


def _job(conn, app_id) -> sqlite3.Row:
    return conn.execute("SELECT j.* FROM jobs j JOIN applications a ON a.job_id = j.id WHERE a.id = ?",
                        (app_id,)).fetchone()


def side_effect_key(conn, app_id) -> str:
    return conn.execute("SELECT idempotency_key FROM applications WHERE id = ?", (app_id,)).fetchone()[0]


# --- 1. schedule ---------------------------------------------------------------------------


SENT_STATES = ("submitting", "submit_unknown", "applied", "replied", "screening", "interview", "offer",
               "rejected", "ghosted")


def company_cap(cfg: AppConfig, company: str | None) -> dict | None:
    """The company's own limit, else `default` for every company (the owner, 2026-12-07: no flooding)."""
    caps = cfg.policy.company_caps
    return caps.get((company or "").strip().lower()) or (caps.get("default") if company else None)


_SENT_CACHE: dict = {"at": None, "db": None, "rows": []}


def _sent_rows(conn: sqlite3.Connection) -> list[tuple[str, str, str]]:
    """(company, app id, first sent ts) of every sent application, read in two queries and kept:
    the per-company query with a subquery per application took 10 s on the VM, and /todo runs it for
    every company (its button timed out in Telegram, 2026-12-07). Read again when any application changes."""
    db = conn.execute("PRAGMA database_list").fetchone()[2]
    stamp = tuple(conn.execute("SELECT COUNT(*), MAX(updated_at) FROM applications").fetchone())
    if _SENT_CACHE["db"] == db and _SENT_CACHE["at"] == stamp:
        return _SENT_CACHE["rows"]
    marks = ", ".join("?" for _ in SENT_STATES)
    first = dict(conn.execute(
        "SELECT entity_id, MIN(ts) FROM events WHERE entity = 'application' "
        "AND to_state IN ('submitting', 'applied') GROUP BY entity_id").fetchall())
    rows = [(str(c or "").strip().lower(), i, first.get(i) or u) for i, c, u in conn.execute(
        f"SELECT a.id, j.company, a.updated_at FROM applications a JOIN jobs j ON j.id = a.job_id "
        f"WHERE a.state IN ({marks})", SENT_STATES).fetchall()]
    _SENT_CACHE.update(at=stamp, db=db, rows=rows)
    return rows


def slots_left(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, company: str | None,
               except_app: str = "") -> int | None:
    """Applications the company still takes in its window (policy.company_caps), or None without a cap.
    The window runs from when each one was sent, not from its last status change: a rejection must not
    push the cooldown out (the owner, 2026-12-07: apply again as soon as the cooldown ends)."""
    cap = company_cap(cfg, company)
    if not cap:
        return None
    since = iso(clock.now() - timedelta(days=int(cap.get("days", 180))))
    name = (company or "").strip().lower()
    used = sum(1 for c, i, ts in _sent_rows(conn) if c == name and i != except_app and ts >= since)
    return int(cap.get("max", 0)) - used


def cap_allows(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, app_id: str) -> bool:
    """A company with a per-candidate limit (policy.company_caps): False when its slots in the window are
    used, or this job is not among the best-scored waiting ones for the slots left."""
    job = _job(conn, app_id)
    left = slots_left(conn, clock, cfg, job["company"], except_app=app_id)
    if left is None:
        return True
    if left <= 0:
        return False
    # The name is compared in Python: SQLite's lower() leaves Cyrillic alone, so every company with a Russian
    # name had its drafts withdrawn as «company application limit» (16 of 23 approved, 2026-12-14).
    name = (job["company"] or "").strip().lower()
    waiting = [app for app, company in conn.execute(
        "SELECT a.id, j.company FROM applications a JOIN jobs j ON j.id = a.job_id "
        "WHERE a.state IN ('draft', 'tailoring', 'ready', 'filling', 'awaiting_approval') "
        "ORDER BY CAST(COALESCE(json_extract(j.data_json, '$.label.score'), 0) AS INTEGER) DESC, a.created_at")
        if (company or "").strip().lower() == name]
    return app_id in waiting[:left]


def schedule(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, queue: Queue, notifier: Notifier,
             limit: int = 20) -> list[str]:
    """Send ready (and approved) applications to the worker. Returns the app ids scheduled."""
    if control.is_paused(conn):
        return []
    heal_lost_fills(conn, clock)
    heal_lost_submits(conn, clock, cfg, notifier)
    now = iso(clock.now())
    stuck = failures.stuck_sites(conn, clock, cfg.policy.pause_site_after_failures)
    unproven = failures.stuck_sites(conn, clock, cfg.policy.pause_site_after_failures, waited=True)
    testing = {failures.where(ApplicationData.from_json(d).platform, url) for d, url in conn.execute(
        "SELECT a.data_json, j.url FROM applications a JOIN jobs j ON j.id = a.job_id "
        "WHERE a.state IN ('filling', 'submitting')").fetchall()} if unproven else set()
    out = []
    # Every ready one is looked at, `limit` are sent: with the LIMIT in SQL the first 20 were capped or
    # deferred (OpenAI's limit) and nothing at all went to the worker for hours (2026-12-06).
    rows = conn.execute("SELECT rowid, * FROM applications WHERE state = 'ready' ORDER BY updated_at").fetchall()
    for app in rows:
        if len(out) >= limit:
            break
        data = ApplicationData.from_json(app["data_json"])
        if cfg.policy.require_cv_approval and not data.approved_cv:
            continue
        if data.deferred_until and data.deferred_until > now:
            continue
        if data.dry_run_done and control.is_dry_run(conn, data.platform or ""):
            continue    # one dry-run report per application until dry run is switched off (S4 review)
        if not data.artifacts.get("pdf") and not data.manual:
            # Made before tectonic: only a .tex, which forms reject (Ashby drops it silently). Build the
            # PDF first: back to draft, the next tailor run renders it.
            transition(conn, clock, "application", app["id"], "tailoring", expected="ready", actor="apply",
                       data={"reason": "no PDF CV"})
            transition(conn, clock, "application", app["id"], "draft", expected="tailoring", actor="apply")
            continue
        if not cap_allows(conn, clock, cfg, app["id"]):
            continue        # the company's own application limit: only its best jobs, only while slots last
        job = _job(conn, app["id"])
        target = email_apply.address_of(job)
        platform = email_apply.PLATFORM if target else platform_of(job["url"], job["source"])
        if host_paused(conn, clock, urlsplit(job["url"]).hostname or ""):
            continue        # it refused us several times today: nothing more goes there until tomorrow
        site = failures.where(platform, job["url"])
        if site in stuck:
            _stuck_note(conn, clock, notifier, site, *stuck[site])
            continue
        if site in unproven and site in testing:
            continue        # the wait is over: one application is the test, the rest go after its result
        if not target and telegram_only(job):
            # A post without a link to a form: the worker would only find that out three days in a row.
            data.platform, data.owner_manual = platform, True
            _save(conn, app["id"], data)
            transition(conn, clock, "application", app["id"], "filling", expected="ready", actor="apply")
            transition(conn, clock, "application", app["id"], "apply_failed", expected="filling", actor="apply",
                       data={"error": "no apply link: a Telegram post without a form"})
            continue
        if platform not in cfg.policy.apply_platforms:
            if not data.manual_notified:
                notifier.send(f"Подай вручную: {job['company']} — {job['title']}\n{job['url']}\n"
                              f"(платформа {platform or 'неизвестна'}: автоподачи нет). CV и письмо в карточке выше.")
                data.manual_notified = True
                _save(conn, app["id"], data)
            continue
        data.platform = platform
        data.attempt += 1
        _save(conn, app["id"], data)
        transition(conn, clock, "application", app["id"], "filling", expected="ready", actor="apply")
        if target:                       # no form to fill: decided here, sent by the VM's queue (ADR 0047)
            _decide_email(conn, clock, cfg, queue, notifier, app["id"], target)
            out.append(app["id"])
            continue
        # An earlier attempt's fill task may still be pending (it was deferred or its worker vanished).
        # Left alive, it is filled long after this one and its stale result trips on_fill_result.
        for old in conn.execute(
                "SELECT id FROM tasks WHERE type = ? AND status IN ('pending', 'running') "
                "AND json_extract(payload_json, '$.app_id') = ? AND idempotency_key != ?",
                (FILL, app["id"], f"fill:{app['id']}:{data.attempt}")).fetchall():
            conn.execute("UPDATE tasks SET status = 'dead', last_error = 'superseded by a newer fill attempt', "
                         "lease_owner = NULL, lease_until = NULL, updated_at = ? WHERE id = ?",
                         (iso(clock.now()), old["id"]))
        queue.enqueue(FILL, {"app_id": app["id"], "platform": platform, "url": form_url(job)},
                      idempotency_key=f"fill:{app['id']}:{data.attempt}", max_attempts=2)
        testing.add(site)
        out.append(app["id"])
    return out


def telegram_only(job) -> bool:
    """A job known only from a Telegram post that links to nothing outside Telegram: there is no form to fill.
    Posts collected before the links were kept (2026-12-23) go to the worker as before."""
    if not _on((urlsplit(job["url"]).hostname or "").lower(), "t.me", "telegram.me"):
        return False
    return (json.loads(job["data_json"] or "{}").get("extra") or {}).get("links") == []


def _stuck_note(conn, clock, notifier, site: str, n: int, cause: str) -> None:
    flag = f"stuck.noted.{site}"
    last = control.get_flag(conn, flag) or ""
    if last < iso(clock.now() - timedelta(hours=failures.STUCK_H)):
        control.set_flag(conn, clock, flag, iso(clock.now()), actor="apply")
        notifier.send(f"⏸ {site}: {n} заявок подряд не прошли по одной причине ({cause}). "
                      f"Новые туда не отправляю {failures.STUCK_H} ч после последней неудачи, потом попробую снова.",
                      silent=True)


def _decide_email(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, queue: Queue, notifier: Notifier,
                  app_id: str, target: tuple[str, bool]) -> None:
    address, plain = target
    job = _job(conn, app_id)
    d = decide_apply(cfg.policy, facts_for(conn, clock, cfg, app_id))
    if d.route is Route.SUBMIT and not plain:
        d = Decision(Route.ASK, ["the post asks for more than a CV"])
    data = _app_data(conn, app_id)
    data.form = {}
    data.decision = {"route": d.route.value, "reasons": d.reasons}
    _save(conn, app_id, data)
    if d.route is Route.SUBMIT:
        _start_submit(conn, clock, queue, app_id, expected="filling")
    elif d.route is Route.ASK:
        rowid = conn.execute("SELECT rowid FROM applications WHERE id = ?", (app_id,)).fetchone()[0]
        transition(conn, clock, "application", app_id, "awaiting_approval", expected="filling", actor="apply",
                   data={"reasons": d.reasons})
        notifier.send(f"✉️ Заявка письмом на {address}: {job['company']} — {job['title']}\n{job['url']}\n"
                      f"Почему нужен ты: {'; '.join(d.reasons)}. «Отправить» шлёт CV и письмо как есть.",
                      buttons=[[("🚀 Отправить", f"s:ok:{rowid}"), ("✋ Не отправлять", f"s:no:{rowid}")]])
    elif d.route is Route.BLOCK:
        transition(conn, clock, "application", app_id, "withdrawn", expected="filling", actor="apply",
                   data={"blocked": d.reasons})
    else:                                  # defer, or a dry run: wait, send nothing
        data.deferred_until = iso(clock.now() + timedelta(hours=12))
        _save(conn, app_id, data)
        transition(conn, clock, "application", app_id, "ready", expected="filling", actor="apply",
                   data={"deferred": d.reasons})
        if d.route is Route.DRY_RUN:
            _notice_once(conn, clock, notifier, "email.dry_noted",
                         f"✉️ Есть отклики письмом (первый на {address}), но для почты включён dry run: "
                         "ничего не отправлено. Включить отправку: /dryrun email off")


# --- 2. resolve the scanned form ----------------------------------------------------------------


def resolve_for(conn: sqlite3.Connection, cfg: AppConfig, kb: KnowledgeBase, app_id: str,
                fields: list[FormField]) -> Resolution:
    job = _job(conn, app_id)
    data = _app_data(conn, app_id)
    arts = data.artifacts
    letter = Path(arts["letter"]).read_text(encoding="utf-8") if arts.get("letter") else None
    job_data = json.loads(job["data_json"] or "{}")
    res = resolve(fields, kb, cfg.policy, job_country=job["country"], lang=job_data.get("lang", "en"),
                  cv_path=f"artifact:{app_id}:pdf" if arts.get("pdf") else None, letter=letter,
                  posting_salary=job_data.get("salary"))
    data.form = {
        "manifest": res.manifest(), "hash": res.manifest_hash(),
        "unanswered": [f.model_dump() for f in res.unanswered],
        "topics_asked": sorted(res.topics_asked), "topics_preapproved": sorted(res.topics_preapproved),
        "labels": {f.key: f.label for f in fields},
        "required_total": sum(1 for f in fields if f.required),
    }
    _save(conn, app_id, data)
    return res


# --- 3. fill result -> decision -----------------------------------------------------------------


def _applied_today(conn, clock, cfg, platform) -> int:
    start = clock.now().astimezone(ZoneInfo(cfg.settings.timezone)).replace(hour=0, minute=0, second=0, microsecond=0)
    rows = conn.execute(
        "SELECT a.data_json, a.id FROM events e JOIN applications a ON a.id = e.entity_id "
        "WHERE e.entity = 'application' "
        "AND e.to_state = 'submitting' AND e.ts >= ?", (iso(start),)).fetchall()
    return len({r[1] for r in rows if json.loads(r[0] or "{}").get("platform") == platform})   # distinct apps


def _similar(conn, app_id, job) -> bool:
    key = norm_company(job["company"])
    rows = conn.execute(
        "SELECT a.id, j.company FROM applications a JOIN jobs j ON j.id = a.job_id WHERE a.id != ? AND a.state IN "
        "('submitting','applied','submit_unknown','replied','screening','interview','offer')", (app_id,)).fetchall()
    return any(norm_company(r["company"]) == key for r in rows)


def facts_for(conn, clock, cfg, app_id) -> ApplyFacts:
    data = _app_data(conn, app_id)
    job = _job(conn, app_id)
    form = data.form
    platform = data.platform or ""
    status = control.SideEffects(conn, clock).status(side_effect_key(conn, app_id))
    return ApplyFacts(
        platform=platform, protected=bool(job["protected"]) or data.manual,
        dry_run=control.is_dry_run(conn, platform), paused=control.is_paused(conn),
        already_applied=status in ("done", "unknown", "planned"), truth_ok=not data.blocked,
        # Only required questions hold an application: an optional one left empty is sent as it is.
        unanswered_questions=sum(1 for f in form.get("unanswered", []) if f.get("required")),
        similar_role_warning=_similar(conn, app_id, job),
        applied_today=_applied_today(conn, clock, cfg, platform),
        topics_asked=frozenset(form.get("topics_asked", [])),
        topics_preapproved=frozenset(form.get("topics_preapproved", [])),
        job_country=job["country"], posting_salary_known=bool(json.loads(job["data_json"] or "{}").get("salary")),
    )


def on_fill_result(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, queue: Queue, notifier: Notifier,
                   app_id: str, r: FillResult) -> Route | None:
    job = _job(conn, app_id)
    data = _app_data(conn, app_id)
    title = f"{job['company']} — {job['title']}"
    if r.screenshot:
        data.screenshots = [*data.screenshots, r.screenshot]
        _save(conn, app_id, data)
    if not r.ok and r.infra:
        worker_broken(conn, clock, notifier, app_id, r.error or "", expected="filling")
        return None
    if not r.ok and (r.gone or r.login or r.blocked):
        _gone_or_login(conn, clock, notifier, app_id, job, r, expected="filling")
        return None
    if not r.ok and r.captcha and data.captcha_retries < CAPTCHA_RETRIES:
        # The owner did not solve it in time: the worker moves on to other sites, this one waits
        # 30 minutes and is tried again (a fresh page often has no challenge). Nothing was sent.
        data.captcha_retries += 1
        data.deferred_until = iso(clock.now() + timedelta(minutes=CAPTCHA_RETRY_MIN))
        _save(conn, app_id, data)
        transition(conn, clock, "application", app_id, "ready", expected="filling", actor="worker",
                   data={"deferred": ["captcha not solved"], "captcha": True, **_captcha_data(r)})
        return None
    if not r.ok:
        transition(conn, clock, "application", app_id, "apply_failed", expected="filling", actor="worker",
                   data={"error": (r.error or "")[:300], "captcha": r.captcha, **_captcha_data(r)})
        # ADR 0038: a failure is not a message. The owner hears at once only what he can pass or fix (a captcha,
        # one message a day per site); the rest comes in the daily summary (services/failures.py) and /pending.
        if r.captcha:
            _notice_once(conn, clock, notifier, f"captcha.noted.{_site(data, job)}",
                         f"🧩 Капча/проверка{_captcha_label(r)}: {title}\n{r.error or ''}\n{job['url']}"
                         + MORE_IN_DIGEST, r.screenshot)
        return None
    if not cap_allows(conn, clock, cfg, app_id):
        # Filled while the company's slots ran out (queued before the cap): it waits, nothing goes out.
        transition(conn, clock, "application", app_id, "ready", expected="filling", actor="apply",
                   data={"deferred": ["company application limit"]})
        return None
    d = decide_apply(cfg.policy, facts_for(conn, clock, cfg, app_id))
    data = _app_data(conn, app_id)
    from . import questions

    # New questions go to the LLM batch pass of the next apply run first (ADR 0032); the owner hears
    # only about what it could not answer (ask_owner_after_batch).
    questions.record(conn, clock, app_id, job["company"], data.form.get("unanswered", []))
    data.decision = {"route": d.route.value, "reasons": d.reasons}
    _save(conn, app_id, data)
    rowid = conn.execute("SELECT rowid FROM applications WHERE id = ?", (app_id,)).fetchone()[0]
    if d.route is Route.SUBMIT:
        _start_submit(conn, clock, queue, app_id, expected="filling")
    elif d.route is Route.ASK:
        transition(conn, clock, "application", app_id, "awaiting_approval", expected="filling", actor="apply",
                   data={"reasons": d.reasons})
        if not cfg.policy.approval_cards and policy_level(cfg) == "L2" and not job["protected"]:
            return d.route          # waits quietly: /questions answers refill it and it goes out alone
        _send(notifier, _approval_text(title, job["url"], data, d.reasons), r.screenshot,
              buttons=[[("🚀 Отправить", f"s:ok:{rowid}"), ("✋ Не отправлять", f"s:no:{rowid}")]])
    elif d.route is Route.DRY_RUN:
        transition(conn, clock, "application", app_id, "awaiting_approval", expected="filling", actor="apply",
                   data={"dry_run": True})
        _send(notifier, "🧪 DRY RUN — форма заполнена, но НЕ отправлена:\n" + _approval_text(title, job["url"], data,
              d.reasons), r.screenshot, buttons=[[("👌 Понятно", f"s:dry:{rowid}")]])
    elif d.route is Route.DEFER:
        if not control.is_paused(conn):        # a pause just waits for /resume; the daily cap waits 12 h
            data.deferred_until = iso(clock.now() + timedelta(hours=12))
            _save(conn, app_id, data)
        transition(conn, clock, "application", app_id, "ready", expected="filling", actor="apply",
                   data={"deferred": d.reasons})
    else:  # BLOCK
        transition(conn, clock, "application", app_id, "withdrawn", expected="filling", actor="apply",
                   data={"blocked": d.reasons})
        notifier.send(f"⛔ Подача остановлена: {title}\n" + "\n".join(d.reasons))
    return d.route


def _start_submit(conn, clock, queue: Queue, app_id: str, expected: str) -> bool:
    key = side_effect_key(conn, app_id)
    se = control.SideEffects(conn, clock)
    state = conn.execute("SELECT state FROM applications WHERE id = ?", (app_id,)).fetchone()[0]
    if state != expected:                      # a late result: nothing is reserved for a submit that will not be
        raise StaleState(f"application {app_id} is {state}, expected {expected}")
    if not se.plan(key, "submit", {"app_id": app_id}):
        return False  # already reserved: never submit twice
    data = _app_data(conn, app_id)
    data.submit_attempt += 1  # a returned form may be approved again
    _save(conn, app_id, data)
    transition(conn, clock, "application", app_id, "submitting", expected=expected, actor="apply")
    if data.platform == email_apply.PLATFORM:
        queue.enqueue(email_apply.EMAIL, {"app_id": app_id}, idempotency_key=f"submit:{app_id}:{data.submit_attempt}",
                      max_attempts=1)
        return True
    queue.enqueue(SUBMIT, {"app_id": app_id, "platform": data.platform, "url": form_url(_job(conn, app_id)),
                           "title": _job(conn, app_id)["title"],
                           "manifest_hash": data.form.get("hash")},
                  idempotency_key=f"submit:{app_id}:{data.submit_attempt}", max_attempts=1)
    return True


def _approval_text(title: str, url: str, data: ApplicationData, reasons: list[str]) -> str:
    form = data.form
    lines = [f"Заявка: {title}", url, ""]
    if reasons:
        lines.append("Почему нужен ты: " + "; ".join(reasons))
    labels = form.get("labels", {})
    lines.append("Заполнено:")
    for m in form.get("manifest", [])[:25]:
        v = "[файл CV]" if m["value"].startswith("artifact:") else m["value"]
        lines.append(f"  • {labels.get(m['key'], m['key'])[:60]}: {v[:80]}")
    unanswered = form.get("unanswered") or []
    required = [f for f in unanswered if f.get("required")]
    from .questions import WORK_ITEM

    work = [f for f in required if WORK_ITEM.search(f.get("label", ""))]
    if work:
        lines.append("🧩 Нужно тестовое задание (сделай и подай сам): " + "; ".join(f["label"][:80] for f in work))
    optional = [f for f in unanswered if not f.get("required")]
    if required:
        lines.append("❗ Обязательные без ответа (без них не отправится):")
        lines += [f"  • {f['label'][:90]}" for f in required]
    if optional:
        lines.append("Необязательные без ответа: " + "; ".join(f["label"][:60] for f in optional))
    return "\n".join(lines)


def _send(notifier, text, screenshot=None, buttons=None) -> None:
    if screenshot and getattr(notifier, "send_file", None):
        notifier.send_file(screenshot, caption="Скриншот формы")
    notifier.send(text, buttons=buttons)


NOTICE_H = 24
MORE_IN_DIGEST = "\nОстальные такие же за сутки придут в дайджесте."


def _site(data: ApplicationData, job) -> str:
    """What a notice about a whole site is about: the platform's name, or the host for the generic applier."""
    platform = data.platform or platform_of(job["url"], job["source"])
    if platform and platform != "generic":
        return platform
    return urlsplit(job["url"]).hostname or "site"


def _notice_once(conn: sqlite3.Connection, clock: Clock, notifier, flag: str, text: str, screenshot=None) -> bool:
    """A condition of a whole site (a captcha wall) is one fact a day, not one message per application: the owner can
    act on it, but not eleven times (ADR 0038). The other applications that hit it are in the daily summary."""
    last = control.get_flag(conn, flag) or ""
    if last and last >= iso(clock.now() - timedelta(hours=NOTICE_H)):
        return False
    control.set_flag(conn, clock, flag, iso(clock.now()), actor="apply")
    _send(notifier, text, screenshot)
    return True


# --- 4. owner decisions on cards --------------------------------------------------------------


def owner_decision(conn: sqlite3.Connection, clock: Clock, queue: Queue, action: str, rowid: int) -> str:
    app = conn.execute("SELECT id, state, data_json FROM applications WHERE rowid = ?", (rowid,)).fetchone()
    if app is None:
        return "Заявка не найдена."
    if app["state"] != "awaiting_approval":
        return f"Заявка в состоянии {app['state']}: решение уже принято."
    if action == "ok":
        if control.is_paused(conn):
            return "Пауза включена: сначала /resume."
        data = ApplicationData.from_json(app["data_json"])
        required = [f for f in data.form.get("unanswered", []) if f.get("required")]
        if required:
            # The click would only bounce back. The questions go to /questions in the bot; once they are
            # answered, refill_answerable() fills the form again and it goes out by itself (the owner,
            # 2026-12-05: never "edit kb/answers.yaml on the VM").
            from . import questions

            job = _job(conn, app["id"])
            questions.record(conn, clock, app["id"], job["company"], data.form.get("unanswered", []))
            data.decision = {"route": Route.ASK.value,
                             "reasons": [f"{len(required)} question(s) without an answer in the KB"]}
            _save(conn, app["id"], data)
            return ("❓ В форме есть обязательные вопросы без ответа — они в /questions: "
                    + "; ".join(f["label"] for f in required)[:300]
                    + ". Ответишь — заявка заполнится заново и уйдёт сама.")
        if not _start_submit(conn, clock, queue, app["id"], expected="awaiting_approval"):
            return "Эта вакансия уже подавалась (ключ занят): второй раз не отправляю."
        record_event(conn, clock, entity="application", entity_id=app["id"], kind="approved", actor="owner",
                     data={"what": "submit"})
        return "🚀 Отправка поставлена в очередь воркера."
    if action == "dry":
        data = _app_data(conn, app["id"])
        data.dry_run_done = True
        _save(conn, app["id"], data)
        transition(conn, clock, "application", app["id"], "ready", expected="awaiting_approval", actor="owner")
        return "👌 Ок. Выключи dry run для платформы (/dryrun <платформа> off), чтобы отправлять по-настоящему."
    if action == "no":
        transition(conn, clock, "application", app["id"], "withdrawn", expected="awaiting_approval", actor="owner")
        return "✋ Не отправляю. Заявка отменена."
    return "Неизвестное действие."


def retry_unknown(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig | None, app_id: str, why: str) -> bool:
    """policy.interrupted_submits = retry: an unknown submit is filled and submitted once more."""
    if cfg is None or cfg.policy.interrupted_submits != "retry":
        return False
    data = _app_data(conn, app_id)
    if data.platform == email_apply.PLATFORM or data.unknown_retries >= 1:       # a letter is never sent twice
        return False
    data.unknown_retries += 1
    data.clear("form", "decision", "changed_refills")
    _save(conn, app_id, data)
    control.SideEffects(conn, clock).resolve(side_effect_key(conn, app_id), "reset", actor="apply")
    transition(conn, clock, "application", app_id, "apply_failed", expected="submit_unknown", actor="apply",
               data={"retry": why})
    job = _job(conn, app_id)
    transition(conn, clock, "application", app_id, "filling", expected="apply_failed", actor="apply")
    Queue(conn, clock, cfg.settings.queue).enqueue(
        FILL, {"app_id": app_id, "platform": data.platform or platform_of(job["url"], job["source"]),
               "url": form_url(job)}, idempotency_key=f"fill:{app_id}:unknown-retry", max_attempts=2)
    return True


def submit_lost(conn: sqlite3.Connection, clock: Clock, notifier: Notifier | None, app_id: str,
                cfg: AppConfig | None = None) -> None:
    """A submit task came back from an expired lease: the outcome is unknown; retried once when the
    owner chose so (policy.interrupted_submits), otherwise left to the owner."""
    key = side_effect_key(conn, app_id)
    se = control.SideEffects(conn, clock)
    if se.status(key) == "planned":            # never overwrite a known outcome (done/failed) (S4 review)
        se.mark(key, "unknown")
    if conn.execute("SELECT state FROM applications WHERE id = ?", (app_id,)).fetchone()[0] == "submitting":
        transition(conn, clock, "application", app_id, "submit_unknown", expected="submitting", actor="apply",
                   data={"error": "worker lease expired during submit"})
    if conn.execute("SELECT state FROM applications WHERE id = ?", (app_id,)).fetchone()[0] != "submit_unknown":
        return                                 # its result had arrived after all
    # A retry frees the key, so only an unknown outcome is retried: a known one means it was (or was not) sent.
    if se.status(key) == "unknown" and retry_unknown(conn, clock, cfg, app_id, "worker lease expired during submit"):
        return
    job = _job(conn, app_id)
    if notifier is not None:
        notifier.send(f"❓ Воркер пропал во время отправки: {job['company']} — {job['title']}\n{job['url']}\n"
                      f"Клик мог произойти. Проверь на сайте: jobpipe effects resolve {key} done|failed")


# --- 5. submit result ---------------------------------------------------------------------------


def _forget_reservation(se: control.SideEffects, key: str) -> None:
    """Nothing went out: drop the reservation. None to drop (a duplicate result, or already reset) is fine:
    it used to raise KeyError, a 500 for the worker, which then retried the post for ~3 minutes (15 times)."""
    with contextlib.suppress(KeyError):
        se.resolve(key, "reset", actor="apply")


def on_submit_result(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, kb: KnowledgeBase | None,
                     notifier: Notifier, app_id: str, r: SubmitResult) -> str:
    job = _job(conn, app_id)
    title = f"{job['company']} — {job['title']}"
    key = side_effect_key(conn, app_id)
    se = control.SideEffects(conn, clock)
    data = _app_data(conn, app_id)
    if r.screenshot:
        data.screenshots = [*data.screenshots, r.screenshot]
        _save(conn, app_id, data)
    if r.changed and not r.clicked:
        _forget_reservation(se, key)             # nothing went out
        if kb is not None and r.new_fields:
            resolve_for(conn, cfg, kb, app_id, r.new_fields)
        data = _app_data(conn, app_id)
        auto = (data.decision or {}).get("route") == Route.SUBMIT.value   # L2, not the owner's Approve
        if auto and data.changed_refills < 1:
            # The answers moved on since the fill (a question answered, a rule added): fill again
            # once, quietly; the new fill goes through decide_apply() like the first one.
            data.changed_refills += 1
            data.clear("form", "decision")
            _save(conn, app_id, data)
            transition(conn, clock, "application", app_id, "awaiting_approval", expected="submitting",
                       actor="worker", data={"reason": "form changed"})
            transition(conn, clock, "application", app_id, "ready", expected="awaiting_approval", actor="apply",
                       data={"refill": "form changed"})
            return "refill"
        transition(conn, clock, "application", app_id, "awaiting_approval", expected="submitting", actor="worker",
                   data={"reason": "form changed"})
        required = [f for f in data.form.get("unanswered", []) if f.get("required")]
        if required:
            # New required questions: they go to the question queue like a first fill's, not an
            # Approve card the owner cannot act on (seen live 2026-12-05: "When can you start?").
            # Answered, refill_answerable() sends the application back to be filled.
            from . import questions

            questions.record(conn, clock, app_id, job["company"], data.form.get("unanswered", []))
            data.decision = {"route": Route.ASK.value,
                             "reasons": [f"{len(required)} question(s) without an answer in the KB"]}
            _save(conn, app_id, data)
            return "changed"
        rowid = conn.execute("SELECT rowid FROM applications WHERE id = ?", (app_id,)).fetchone()[0]
        _send(notifier, "🔄 Форма изменилась с момента заполнения, проверь заново:\n"
              + _approval_text(title, job["url"], _app_data(conn, app_id), []), r.screenshot,
              buttons=[[("🚀 Отправить", f"s:ok:{rowid}"), ("✋ Не отправлять", f"s:no:{rowid}")]])
        return "changed"
    if not r.clicked and r.infra:
        _forget_reservation(se, key)             # the browser never opened: nothing went out
        worker_broken(conn, clock, notifier, app_id, r.error or "", expected="submitting")
        return "infra"
    if not r.clicked and (r.gone or r.login or r.blocked):
        _forget_reservation(se, key)             # nothing went out
        _gone_or_login(conn, clock, notifier, app_id, job, r, expected="submitting")
        return "gone" if r.gone else "blocked" if r.blocked else "login"
    if not r.clicked:
        _forget_reservation(se, key)             # failed before the click: nothing went out, may retry
        transition(conn, clock, "application", app_id, "apply_failed", expected="submitting", actor="worker",
                   data={"error": (r.error or "")[:300], **({"captcha": True} if r.captcha else {}),
                         **_captcha_data(r)})
        if r.captcha:                            # ADR 0038: the rest of the failures are in the daily summary
            _notice_once(conn, clock, notifier, f"captcha.noted.{_site(data, job)}",
                         f"🧩 Капча{_captcha_label(r)}, ничего не ушло: {title}\n{r.error or ''}\n{job['url']}"
                         + MORE_IN_DIGEST, r.screenshot)
        return "failed"
    if r.confirmed:
        se.mark(key, "done")
        transition(conn, clock, "application", app_id, "applied", expected="submitting", actor="worker",
                   data=_captcha_data(r) or None)
        _send(notifier, f"✅ Отправлено: {title}\n{job['url']}", r.screenshot)
        return "applied"
    se.mark(key, "unknown")
    transition(conn, clock, "application", app_id, "submit_unknown", expected="submitting", actor="worker",
               data={"error": (r.error or "")[:300]})
    if retry_unknown(conn, clock, cfg, app_id, "no confirmation after the click"):
        return "retry"
    _send(notifier, f"❓ Нажал «отправить», но подтверждения не видно: {title}\n{job['url']}\n"
          f"Проверь на сайте и реши: jobpipe effects resolve {key} done|failed", r.screenshot)
    return "unknown"


def workers_status(conn: sqlite3.Connection, clock: Clock, stale_s: int = 180) -> list[tuple[str, bool, str]]:
    """(worker id, online, last_seen) for /status."""
    cutoff = iso(clock.now() - timedelta(seconds=stale_s))
    return [(r["id"], r["last_seen"] >= cutoff, r["last_seen"])
            for r in conn.execute("SELECT id, last_seen FROM workers ORDER BY id").fetchall()]


def answer_questions(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, notifier: Notifier, router, kb) -> dict:
    """The batch pass over new form questions (ADR 0032), then one message with the first question left for
    the owner, if the queue was empty before or the last reminder is old (never a burst of cards)."""
    from . import questions

    before = len(questions.open_ids(conn)) - questions.untried(conn)
    swept = questions.sweep(conn, clock, cfg, kb)     # questions the KB answers since they were asked
    out = questions.auto_answer(conn, clock, cfg, router, kb)
    out["answered"] += swept
    out["refilled"] = refill_answerable(conn, clock, cfg, kb)
    if out["for_owner"] and (before <= 0 or questions.nudge_due(conn, clock)):
        q_text, q_buttons = questions.next_card(conn, clock, cfg,
                                                f"🤖 Ответил сам из базы знаний: {out['answered']}." if out["answered"]
                                                else "")
        notifier.send(q_text, buttons=q_buttons)
    return out


LOGIN_RETRY_H, LOGIN_RETRIES, LOGIN_NOTE_H = 6, 4, 24
BLOCK_HOST_AFTER, BLOCK_HOST_H = 3, 24


def _note_refusal(conn: sqlite3.Connection, clock: Clock, host: str) -> int:
    """Count one refusal (403, 429, a bot wall) by `host` within the last BLOCK_HOST_H hours; the count lives in
    a control flag as «window start|count». Returns the count."""
    flag = f"blocked.hits.{host}"
    since, _, n = (control.get_flag(conn, flag) or "").partition("|")
    if not since or not n.isdigit() or since < iso(clock.now() - timedelta(hours=BLOCK_HOST_H)):
        since, n = iso(clock.now()), "0"
    control.set_flag(conn, clock, flag, f"{since}|{int(n) + 1}", actor="apply")
    return int(n) + 1


def host_paused(conn: sqlite3.Connection, clock: Clock, host: str) -> bool:
    """CLAUDE.md: a refusal stops the platform. Each refused application waits a day on its own; after
    BLOCK_HOST_AFTER refusals by one host within a day nothing else is sent there either (himalayas answered
    18 applications in a row with 403, 2026-12-11). One refusal is often a hiccup, so the pause starts at three."""
    since, _, n = (control.get_flag(conn, f"blocked.hits.{host}") or "").partition("|") if host else ("", "", "")
    return (bool(since) and n.isdigit() and int(n) >= BLOCK_HOST_AFTER
            and since >= iso(clock.now() - timedelta(hours=BLOCK_HOST_H)))


def _gone_or_login(conn, clock, notifier, app_id: str, job, r, expected: str) -> None:
    """A closed/expired/404 posting is normal: the job is closed and the application withdrawn without a
    message (the dashboard and /funnel count them). A sign-in wall waits for the owner: one message per
    site a day, and the application is tried again every 6 hours, at most 4 times."""
    from urllib.parse import urlsplit

    if r.gone:
        transition(conn, clock, "application", app_id, "withdrawn", expected=expected, actor="worker",
                   data={"gone": (r.error or "")[:200]})
        if job["state"] not in ("closed",):
            transition(conn, clock, "job", job["id"], "closed", actor="worker", data={"gone": (r.error or "")[:200]})
        return
    host = urlsplit(job["url"]).hostname or "сайт"
    if r.blocked:
        # No bypassing defences (CLAUDE.md): this site waits a day, the owner hears once a day.
        hits = _note_refusal(conn, clock, host) if host != "сайт" else 0
        data = _app_data(conn, app_id)
        data.deferred_until = iso(clock.now() + timedelta(hours=24))
        _save(conn, app_id, data)
        if expected == "submitting":
            transition(conn, clock, "application", app_id, "awaiting_approval", expected=expected, actor="worker",
                       data={"reason": "blocked"})
            expected = "awaiting_approval"
        transition(conn, clock, "application", app_id, "ready", expected=expected, actor="worker",
                   data={"deferred": ["blocked"], "error": (r.error or "")[:200]})
        flag = f"blocked.noted.{host}"
        last = control.get_flag(conn, flag) or ""
        if not last or last < iso(clock.now() - timedelta(hours=LOGIN_NOTE_H)):
            control.set_flag(conn, clock, flag, iso(clock.now()), actor="apply")
            _send(notifier, f"⛔ {host} отказывает в подаче ({(r.error or '')[:120]}). Обходить не буду: "
                  f"эта заявка подождёт сутки; после {BLOCK_HOST_AFTER} отказов за сутки жду по всему сайту.",
                  r.screenshot)
        if hits == BLOCK_HOST_AFTER:
            log.warning("%s refused %d applications within %d h: paused", host, hits, BLOCK_HOST_H)
        return
    # The page that asks for the sign-in is not always the job's site: the worker's message names it
    # (Hacker News -> news.ycombinator.com, the wall is on ycombinator.com).
    wall = re.search(r"sign in needed on ([\w.-]+)", r.error or "")
    host = wall.group(1) if wall else host
    data = _app_data(conn, app_id)
    data.login_retries += 1
    if data.login_retries > LOGIN_RETRIES:
        _save(conn, app_id, data)
        transition(conn, clock, "application", app_id, "apply_failed", expected=expected, actor="worker",
                   data={"error": "sign in needed"})
        return
    data.deferred_until = iso(clock.now() + timedelta(hours=LOGIN_RETRY_H))
    _save(conn, app_id, data)
    if expected == "submitting":
        transition(conn, clock, "application", app_id, "awaiting_approval", expected=expected, actor="worker",
                   data={"reason": "sign in needed"})
        expected = "awaiting_approval"
    transition(conn, clock, "application", app_id, "ready", expected=expected, actor="worker",
               data={"deferred": ["sign in needed"], "login": host})
    flag = f"login.noted.{host}"
    last = control.get_flag(conn, flag) or ""
    if not last or last < iso(clock.now() - timedelta(hours=LOGIN_NOTE_H)):
        control.set_flag(conn, clock, flag, iso(clock.now()), actor="apply")
        _send(notifier, f"🔑 Нужно войти на {host} в браузере воркера (на ноутбуке), иначе не подать.\n"
              f"Заявки туда повторю сами каждые {LOGIN_RETRY_H} ч. Пример: {job['company']} — {job['title']}",
              r.screenshot)


INFRA_RETRY_MIN, INFRA_NOTE_H = 30, 6


def worker_broken(conn, clock, notifier, app_id: str, error: str, expected: str) -> None:
    """The laptop worker could not run the task (its browser did not start, or it died three times on
    it): the application goes back to `ready` for a later attempt, and the owner hears once in 6 hours,
    not once per application."""
    data = _app_data(conn, app_id)
    data.deferred_until = iso(clock.now() + timedelta(minutes=INFRA_RETRY_MIN))
    _save(conn, app_id, data)
    if expected == "submitting":
        transition(conn, clock, "application", app_id, "awaiting_approval", expected=expected, actor="worker",
                   data={"reason": "worker broken"})
        expected = "awaiting_approval"
    transition(conn, clock, "application", app_id, "ready", expected=expected, actor="worker",
               data={"deferred": ["worker broken"], "error": error[:200]})
    last = control.get_flag(conn, "worker.broken_noted") or ""
    if notifier is not None and (not last or last < iso(clock.now() - timedelta(hours=INFRA_NOTE_H))):
        control.set_flag(conn, clock, "worker.broken_noted", iso(clock.now()), actor="apply")
        if "closed during the task" in error:        # worker/errors.py BROWSER_LOST: not a broken install
            _send(notifier, "🛠 Браузер воркера закрылся посреди задачи (ноутбук уходил в сон или закрыли окно): "
                  f"заявки подождут {INFRA_RETRY_MIN} минут и повторятся сами.")
            return
        _send(notifier, "🛠 Воркер на ноутбуке не может работать, заявки ждут и будут повторены сами.\n"
              f"{error[:300]}\nОбычно лечится: uv sync --group worker --group userbot")


# --- /pending: the applications that wait for the owner, one message to tap through ----------------

def pending_rows(conn: sqlite3.Connection) -> list[sqlite3.Row]:
    """Applications waiting for the owner: filled and waiting for Approve, or sent with no confirmation
    seen. Oldest first; «Позже» moves one to the end."""
    return conn.execute(
        "SELECT a.rowid, a.id, a.state, a.data_json, j.company, j.title, j.url FROM applications a "
        "JOIN jobs j ON j.id = a.job_id WHERE (a.state IN ('awaiting_approval', 'submit_unknown') OR (a.state = "
        "'apply_failed' AND json_extract(a.data_json, '$.owner_manual'))) "
        "ORDER BY COALESCE(json_extract(a.data_json, '$.later_at'), ''), a.updated_at").fetchall()


def last_screenshot(data_json: str | None) -> str | None:
    """The newest screenshot of an application that still exists on disk (the one after the click)."""
    for path in reversed(ApplicationData.from_json(data_json).screenshots):
        if Path(path).exists():
            return path
    return None


def pending_screenshot(conn: sqlite3.Connection, rowid: int) -> str | None:
    row = conn.execute("SELECT data_json FROM applications WHERE rowid = ?", (rowid,)).fetchone()
    return last_screenshot(row["data_json"]) if row else None


def pending_card(conn: sqlite3.Connection, note: str = "") -> tuple[str, list]:
    rows = pending_rows(conn)
    head = (note + "\n\n") if note else ""
    if not rows:
        return head + "✅ Заявок, которые ждут тебя, нет.", []
    r = rows[0]
    title = f"{r['company']} — {r['title']}"
    if r["state"] == "apply_failed":
        last = conn.execute("SELECT data_json FROM events WHERE entity = 'application' AND entity_id = ? "
                            "AND to_state = 'apply_failed' ORDER BY id DESC LIMIT 1", (r["id"],)).fetchone()
        err = str(json.loads(last["data_json"] or "{}").get("error") or "") if last else ""
        text = (f"{head}📨 Ждут тебя: {len(rows)}\n\n🙋 Три попытки отправить не удались:\n{title}\n{r['url']}\n"
                + (f"Последняя ошибка: {err[:200]}\n" if err else "")
                + "Подай сам по ссылке или откажись — робот больше не пробует.")
        return text, [[("✅ Подал сам", f"p:mdone:{r['rowid']}"), ("✋ Не подавать", f"p:mskip:{r['rowid']}")],
                      [("➡️ Позже", f"p:later:{r['rowid']}")]]
    if r["state"] == "submit_unknown":
        text = (f"{head}📨 Ждут тебя: {len(rows)}\n\n❓ Нажал «отправить», но подтверждения не видел:\n{title}\n"
                f"{r['url']}\nПосмотри скрин страницы после нажатия, сайт или почту: ушла ли заявка.")
        last = [("➡️ Позже", f"p:later:{r['rowid']}")]
        if last_screenshot(r["data_json"]):
            last.insert(0, ("📷 Скрин", f"p:shot:{r['rowid']}"))
        return text, [[("✅ Ушла", f"p:done:{r['rowid']}"), ("❌ Не ушла", f"p:fail:{r['rowid']}")], last]
    data = ApplicationData.from_json(r["data_json"])
    reasons = (data.decision or {}).get("reasons") or []
    text = f"{head}📨 Ждут тебя: {len(rows)}\n\n" + _approval_text(title, r["url"], data, reasons)
    return text, [[("🚀 Отправить", f"p:ok:{r['rowid']}"), ("✋ Не отправлять", f"p:no:{r['rowid']}")],
                  [("➡️ Позже", f"p:later:{r['rowid']}")]]


def pending_action(conn: sqlite3.Connection, clock: Clock, queue: Queue, action: str, rowid: int) -> str:
    app = conn.execute("SELECT id, state FROM applications WHERE rowid = ?", (rowid,)).fetchone()
    if app is None:
        return "Заявка не найдена."
    if action in ("ok", "no"):
        return owner_decision(conn, clock, queue, action, rowid)
    if action == "later":
        data = _app_data(conn, app["id"])
        data.later_at = iso(clock.now())
        _save(conn, app["id"], data)
        return "➡️ В конец очереди."
    if action in ("mdone", "mskip") and app["state"] == "apply_failed":
        if action == "mdone":
            key = side_effect_key(conn, app["id"])
            with contextlib.suppress(KeyError):
                control.SideEffects(conn, clock).resolve(key, "done")
            transition(conn, clock, "application", app["id"], "applied", expected="apply_failed", actor="owner",
                       data={"by": "owner by hand"})
            return "✅ Отмечена как поданная тобой."
        transition(conn, clock, "application", app["id"], "withdrawn", expected="apply_failed", actor="owner",
                   data={"reason": "owner declined after 3 failed tries"})
        return "✋ Не подаём. Заявка отменена."
    if action in ("done", "fail") and app["state"] == "submit_unknown":
        key = side_effect_key(conn, app["id"])
        se = control.SideEffects(conn, clock)
        with contextlib.suppress(KeyError):
            se.resolve(key, "done" if action == "done" else "failed")
        transition(conn, clock, "application", app["id"], "applied" if action == "done" else "apply_failed",
                   expected="submit_unknown", actor="owner")
        return "✅ Отмечена как отправленная." if action == "done" else "❌ Отмечена как не отправленная."
    return f"Заявка уже в состоянии {app['state']}."


REFILL_PER_RUN = 30


def refill_answerable(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, kb: KnowledgeBase) -> int:
    """Applications waiting only for answers (route ASK because of unanswered questions) whose every
    required question the KB answers now go back to `ready`: the next fill sends them by themselves
    (L2 through decide_apply). The owner is never asked for what the KB already holds."""
    from .questions import refill

    n = 0
    for row in conn.execute("SELECT id, data_json FROM applications WHERE state = 'awaiting_approval' "
                            "ORDER BY updated_at").fetchall():
        if n >= REFILL_PER_RUN:
            break
        data = ApplicationData.from_json(row["data_json"])
        reasons = (data.decision or {}).get("reasons") or []
        if not reasons or not all("without an answer" in r for r in reasons):
            continue                                  # sensitive, protected, dry run: not ours to send
        required = [FormField(**f) for f in data.form.get("unanswered", []) if f.get("required")]
        job = _job(conn, row["id"])
        res = resolve(required, kb, cfg.policy, job_country=job["country"])
        if not res.unanswered:                       # none required left (or the KB answers them now)
            n += refill(conn, clock, [row["id"]])
    return n


MAX_TRIES = 3                                         # tries per application before the owner is asked
REQUEUE_FLAG, REQUEUE_HOUR = "apply.requeued_on", 6     # local date of the last daily requeue; 06:00


def requeue_failed(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, *, force: bool = False) -> int:
    """Once a day from 06:00 local time (the owner, 2026-12-06): every failed application goes back to be
    filled again. Fixes made during the night then reach every case, and a captcha or a site that was
    down may be gone by morning. Only applications that never went out: a side effect that is done or
    unknown (the click may have happened) stays with the owner. The fill goes through decide_apply()
    like any other."""
    from zoneinfo import ZoneInfo

    local = clock.now().astimezone(ZoneInfo(cfg.settings.timezone))
    today = local.date().isoformat()
    if not force and (local.hour < REQUEUE_HOUR or control.get_flag(conn, REQUEUE_FLAG) == today):
        return 0
    control.set_flag(conn, clock, REQUEUE_FLAG, today, actor="apply")
    se = control.SideEffects(conn, clock)
    queue = Queue(conn, clock, cfg.settings.queue)
    n = 0
    for row in conn.execute("SELECT id FROM applications WHERE state = 'apply_failed'").fetchall():
        app_id = row["id"]
        key = side_effect_key(conn, app_id)
        status = se.status(key)
        if status in ("done", "unknown"):
            continue
        last = conn.execute("SELECT data_json FROM events WHERE entity = 'application' AND entity_id = ? "
                            "AND to_state = 'apply_failed' ORDER BY id DESC LIMIT 1", (app_id,)).fetchone()
        if last and "company application limit" in (last["data_json"] or ""):
            # Refused by the company's own limit: another try is refused again; it is withdrawn.
            transition(conn, clock, "application", app_id, "withdrawn", expected="apply_failed", actor="apply",
                       data={"reason": "company application limit"})
            continue
        data = _app_data(conn, app_id)
        if data.owner_manual:
            continue                                   # already with the owner in /pending
        if data.requeues >= MAX_TRIES - 1:
            # Three tries failed (the owner, 2026-12-06): the owner sends it himself or drops it.
            data.owner_manual = True
            _save(conn, app_id, data)
            continue
        if status in ("failed", "planned"):
            se.resolve(key, "reset", actor="apply")
        data.requeues += 1
        data.clear("form", "decision", "changed_refills")
        _save(conn, app_id, data)
        job = _job(conn, app_id)
        transition(conn, clock, "application", app_id, "filling", expected="apply_failed", actor="apply",
                   data={"requeue": today})
        queue.enqueue(FILL, {"app_id": app_id, "platform": data.platform or platform_of(job["url"], job["source"]),
                             "url": form_url(job), "title": job["title"]},
                      idempotency_key=f"fill:{app_id}:requeue-{today}-{data.requeues}", max_attempts=2)
        n += 1
    return n


LOST_FILL_MIN = 30


def heal_lost_fills(conn: sqlite3.Connection, clock: Clock) -> int:
    """An application in `filling` with no fill task pending or running will never be filled: its task was a
    no-op or died unreported. On 2026-12-06 requeue_failed ran twice in a day, the second enqueue reused the
    first one's idempotency key and returned the finished task: 47 applications sat in `filling` for 6 days,
    seen by nobody. Back to `ready`: the next schedule() fills them again under a new key."""
    cutoff = iso(clock.now() - timedelta(minutes=LOST_FILL_MIN))
    rows = conn.execute(
        "SELECT a.id FROM applications a WHERE a.state = 'filling' AND a.updated_at < ? AND NOT EXISTS ("
        "SELECT 1 FROM tasks t WHERE t.type = ? AND t.status IN ('pending', 'running') "
        "AND json_extract(t.payload_json, '$.app_id') = a.id)", (cutoff, FILL)).fetchall()
    for row in rows:
        transition(conn, clock, "application", row["id"], "ready", expected="filling", actor="apply",
                   data={"deferred": ["fill task lost"]})
    return len(rows)


def heal_lost_submits(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, notifier: Notifier | None) -> int:
    """An application in `submitting` for 30+ minutes with no submit task pending or running is a ghost: two of
    them sat there on 2026-12-12, invisible in /pending. Two cases tell apart by the task of this attempt
    (`submit:<app>:<attempt>`): none, or one that finished before the application entered `submitting`, means
    the worker was never handed this attempt and nothing went out (reservation dropped, `apply_failed`, the
    morning requeue takes it); one that finished after it means the click may have happened and the result was
    lost, which is a lost lease (`submit_lost`: unknown, retried once or left to the owner)."""
    cutoff = iso(clock.now() - timedelta(minutes=LOST_FILL_MIN))
    se = control.SideEffects(conn, clock)
    n = 0
    for row in conn.execute(
            "SELECT a.id, (SELECT max(e.ts) FROM events e WHERE e.entity = 'application' AND e.entity_id = a.id "
            "AND e.to_state = 'submitting') AS since FROM applications a WHERE a.state = 'submitting' AND NOT EXISTS ("
            "SELECT 1 FROM tasks t WHERE t.type IN (?, ?) AND t.status IN ('pending', 'running') "
            "AND json_extract(t.payload_json, '$.app_id') = a.id)", (SUBMIT, email_apply.EMAIL)).fetchall():
        app_id, since = row["id"], row["since"]
        if not since or since >= cutoff:
            continue
        task = conn.execute("SELECT updated_at FROM tasks WHERE idempotency_key = ?",
                            (f"submit:{app_id}:{_app_data(conn, app_id).submit_attempt}",)).fetchone()
        if task is not None and task["updated_at"] >= since:
            submit_lost(conn, clock, notifier, app_id, cfg=cfg)
        else:
            _forget_reservation(se, side_effect_key(conn, app_id))
            transition(conn, clock, "application", app_id, "apply_failed", expected="submitting", actor="apply",
                       data={"error": "the submit task was never created for this attempt: nothing went out"})
        n += 1
    return n
