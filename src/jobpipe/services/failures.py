"""Failed applications in the daily digest (ADR 0038): one summary a day instead of one message per failure.

A failure is still an `apply_failed` transition that carries the error text; it is retried by the daily requeue and
lands in /pending after three tries. Nothing here changes how a failure is handled. This module reads those events
back and tells the owner what failed since the last summary, grouped by cause, and what has become of each
application since (sent on a retry, will be retried, waits in /pending).

Only events that carry an `error` count. An `apply_failed` the owner set himself (`actor = owner`) and the automatic
second go at an unconfirmed click (`{"retry": ...}`, the application is already `filling` again) are no failures.
"""

from __future__ import annotations

import json
import re
import sqlite3
from collections import Counter
from dataclasses import dataclass
from datetime import timedelta
from urllib.parse import urlsplit

from ..clock import Clock, iso
from . import control

REPORTED = "failures.reported_at"     # up to when the last summary told the owner
WINDOW_H = 24                         # how far back the first summary looks
MAX_CAUSES = 8                        # lines in a summary; the rest are counted
STUCK_H, STUCK_LOOK_DAYS = 24, 14       # a stuck site waits this long; how far back its failures are read
MANUAL_LINKS = 8                      # pages without a form are listed with their links, the rest are counted

# (key, pattern on the error text, label). The first match wins. The texts are what the worker and the Applier report
# (worker/appliers.py, worker/agent.py, worker/errors.py, services/apply.py), as seen in the events of 2026-12-10..13;
# what none of them matches is «other» and shows its own words.
CAUSES: tuple[tuple[str, re.Pattern[str], str], ...] = tuple(
    (key, re.compile(pattern, re.I), label) for key, pattern, label in (
        ("left_form", r"not on the application form any more", "страница ушла с формы"),
        ("login", r"sign in|sign-in|log in", "нужен вход на сайте"),
        ("no_form", r"no form fields|no apply link", "нет формы и ссылки Apply (пост, письмо)"),
        ("captcha", r"captcha|bot check", "капча или проверка на бота"),
        ("limit", r"company application limit", "лимит заявок в компании"),
        ("empty_required", r"required fields still empty", "обязательные поля остались пустыми"),
        ("refused", r"form was refused|refused the response", "сайт отклонил форму"),
        ("submit_button", r"submit selector not found|submit button could not be clicked|no response button",
         "кнопка отправки не нашлась или не нажалась"),
        ("no_option", r"no option '", "в списке нет нужного варианта"),
        ("hh", r"^hh\b", "hh: окно отклика"),
        ("closed", r"has been closed|TargetClosed|closed during the task", "браузер воркера закрылся посреди задачи"),
        ("network", r"ReadError|ConnectError|ConnectTimeout|RemoteProtocolError|ConnectionError|WinError",
         "связь ноутбука с сервером оборвалась"),
        ("timeout", r"timeout|timed out", "таймаут на странице"),
    ))
OTHER = ("other", "прочее")
# Causes that are the site's, whatever the job: a form with a question nobody answered says nothing about the next one,
# and a lost connection or a closed browser is the laptop's.
SITE_CAUSES = frozenset({"left_form", "login", "captcha", "submit_button", "hh", "timeout"})
# What the example adds: the words after the first colon («required fields still empty after filling: Salary»), or the
# whole text when the field name stands before it («Location: no option 'Almaty' in the list»).
AFTER_COLON = frozenset({"empty_required", "refused"})
WHOLE_TEXT = frozenset({"no_option", "other"})


@dataclass(frozen=True)
class Failed:
    app_id: str
    error: str
    state: str          # the application's state now
    manual: bool        # it waits for the owner in /pending
    company: str
    title: str
    url: str
    where: str          # the platform, or the host for the generic applier
    ts: str


def classify(error: str | None) -> tuple[str, str]:
    """(key, label) of the cause an error text belongs to."""
    text = error or ""
    for key, pattern, label in CAUSES:
        if pattern.search(text):
            return key, label
    return OTHER


def where(platform: str | None, url: str) -> str:
    if platform and platform != "generic":
        return platform
    host = urlsplit(url or "").hostname or "?"
    return host.removeprefix("www.")


def collect(conn: sqlite3.Connection, since: str, until: str | None = None) -> list[Failed]:
    """The applications that failed in [since, until) (ISO moments), each by its latest failure, oldest first."""
    rows = conn.execute(
        "SELECT e.entity_id, e.ts, e.data_json AS edata, a.state, a.data_json AS adata, "
        "j.company, j.title, j.url FROM events e JOIN applications a ON a.id = e.entity_id "
        "JOIN jobs j ON j.id = a.job_id WHERE e.entity = 'application' AND e.kind = 'transition' "
        "AND e.to_state = 'apply_failed' AND json_extract(e.data_json, '$.error') IS NOT NULL "
        "AND e.ts >= ? AND e.ts < ? ORDER BY e.ts, e.id", (since, until or "9999")).fetchall()
    latest: dict[str, Failed] = {}
    for r in rows:
        edata = json.loads(r["edata"] or "{}")
        adata = json.loads(r["adata"] or "{}")
        latest.pop(r["entity_id"], None)                      # a later failure of the same application replaces it
        latest[r["entity_id"]] = Failed(
            app_id=r["entity_id"], error=str(edata.get("error") or ""), state=r["state"],
            manual=bool(adata.get("owner_manual")), company=r["company"] or "", title=r["title"] or "",
            url=r["url"] or "", where=where(adata.get("platform"), r["url"] or ""), ts=r["ts"])
    return list(latest.values())


def stuck_sites(conn: sqlite3.Connection, clock: Clock, after: int | None,
                waited: bool = False) -> dict[str, tuple[int, str]]:
    """{site: (applications, cause)} where the last `after` applications or more failed for the same reason of the
    site's own and nothing went out in between. A site is left alone for STUCK_H hours after its latest failure;
    then one more failure starts the next wait, and one success ends it. With `waited`, also the sites whose wait is
    over and which have not shown yet that they work: they get one application at a time."""
    if not after:
        return {}
    rows = conn.execute(
        "SELECT e.entity_id, e.ts, e.to_state, json_extract(e.data_json, '$.error') AS error, "
        "json_extract(a.data_json, '$.platform') AS platform, j.url FROM events e "
        "JOIN applications a ON a.id = e.entity_id JOIN jobs j ON j.id = a.job_id "
        "WHERE e.entity = 'application' AND e.kind = 'transition' AND e.to_state IN ('apply_failed', 'applied') "
        "AND e.actor != 'owner' AND e.ts >= ? ORDER BY e.id DESC",
        (iso(clock.now() - timedelta(days=STUCK_LOOK_DAYS)),)).fetchall()
    fresh = iso(clock.now() - timedelta(hours=STUCK_H))
    causes: dict[str, str] = {}
    apps: dict[str, set[str]] = {}
    ended: set[str] = set()
    for r in rows:                                              # the newest first
        site = where(r["platform"], r["url"] or "")
        if site in ended or (r["to_state"] == "apply_failed" and r["error"] is None):
            continue
        key = "" if r["to_state"] == "applied" else classify(r["error"])[0]
        if key not in SITE_CAUSES or causes.setdefault(site, key) != key or (
                not waited and site not in apps and r["ts"] < fresh):
            ended.add(site)
            continue
        apps.setdefault(site, set()).add(r["entity_id"])
    labels = {k: label for k, _, label in CAUSES}
    return {w: (len(ids), labels[causes[w]]) for w, ids in apps.items() if len(ids) >= after}


def _outcome(f: Failed) -> str:
    """What has become of the application since: sent | retry | manual | dropped | busy."""
    if f.state == "applied":
        return "sent"
    if f.state in ("awaiting_approval", "submit_unknown") or (f.state == "apply_failed" and f.manual):
        return "manual"                                       # what /pending lists
    if f.state == "apply_failed":
        return "retry"                                        # the daily requeue, from 06:00 local, three tries
    if f.state == "withdrawn":
        return "dropped"
    return "busy"


def _detail(key: str, f: Failed) -> str:
    """What the site or the form said, in a few words, without Playwright's call log."""
    text = f.error.split("Call log", 1)[0]
    if key in AFTER_COLON and ":" in text:
        text = text.split(":", 1)[1]
    elif key not in WHOLE_TEXT:
        return ""
    return " ".join(text.split())[:80]


def _line(key: str, label: str, fs: list[Failed]) -> str:
    places = ", ".join(f"{w} {n}" for w, n in Counter(f.where for f in fs).most_common(3))
    ex = fs[-1]
    example = f"{ex.company} — {ex.title}".strip(" —")
    if detail := _detail(key, ex):
        example += f": {detail}"
    out = f"• {label}: {len(fs)} ({places}), напр. {example[:130]}"
    if key == "no_form":                                       # these are for the owner's hands: he needs the links
        shown = [f for f in fs if f.url][-MANUAL_LINKS:]
        out += "".join(f"\n   {f.url}" for f in shown)
        if len(fs) > len(shown):
            out += f"\n   …и ещё {len(fs) - len(shown)} (после третьей попытки будут в /pending)"
    return out


def summary(conn: sqlite3.Connection, since: str, until: str | None = None) -> str:
    """The text for the digest and /failures, or "" when nothing failed in the window."""
    items = collect(conn, since, until)
    if not items:
        return ""
    now = Counter(_outcome(f) for f in items)
    parts = [f"{label} {now[k]}" for k, label in (
        ("sent", "ушли при повторе"), ("retry", "повторю сама"), ("manual", "ждут тебя в /pending"),
        ("dropped", "сняты"), ("busy", "в работе")) if now[k]]
    out = [f"Не вышло с прошлой сводки: {len(items)}. Сейчас: {', '.join(parts)}."]
    causes: dict[tuple[str, str], list[Failed]] = {}
    for f in items:
        causes.setdefault(classify(f.error), []).append(f)
    ranked = sorted(causes.items(), key=lambda kv: -len(kv[1]))
    out += [_line(key, label, fs) for (key, label), fs in ranked[:MAX_CAUSES]]
    if len(ranked) > MAX_CAUSES:
        rest = ranked[MAX_CAUSES:]
        out.append(f"…и ещё причин: {len(rest)}, заявок: {sum(len(fs) for _, fs in rest)}")
    return "\n".join(out)


def window_start(conn: sqlite3.Connection, clock: Clock) -> str:
    """Where the next summary starts: where the last one that reached the owner ended, else a day back."""
    return control.get_flag(conn, REPORTED) or iso(clock.now() - timedelta(hours=WINDOW_H))


def mark_reported(conn: sqlite3.Connection, clock: Clock, until: str) -> None:
    """The summary that looked up to `until` reached the owner: the next one starts there. A muted or failed digest
    leaves the mark where it was, so nothing is lost; a failure between the build and the mark is not skipped."""
    control.set_flag(conn, clock, REPORTED, until, actor="digest")
