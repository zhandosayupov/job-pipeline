"""`jobpipe run collect`: fetch every enabled source, store new postings, prefilter, dedupe, detect
closures, record per-source stats and alert on unhealthy sources.

Each source is isolated: one failing source never stops the others.
"""

from __future__ import annotations

import json
import logging
import sqlite3
from dataclasses import dataclass, field
from datetime import datetime, timedelta

from ..adapters.http import Http
from ..adapters.sources import ATS_SOURCES, SOURCES, FetchOutcome, SourceContext
from ..adapters.sources.russian import hh_search_urls, parse_hh_search
from ..adapters.storage.db import tx
from ..clock import Clock, iso, parse_iso
from ..config.settings import AppConfig
from ..domain import states
from ..domain.job import KIND_RANK, Posting
from ..ports.notifier import Notifier
from . import control, deeplink
from . import text as T
from .events import create_entity, transition
from .prefilter import decide
from .protected import ProtectedPool

log = logging.getLogger(__name__)
LIVE_STATES = ("prefiltered", "labeled", "shortlisted")
DESCRIPTION_CHARS = 8000
WEB_SCAN = "scan.web"                      # leased by the laptop worker only (no VM handler)
HH_RAISE = "hh.raise"                      # «Поднять в поиске» on the owner's hh resumes (each once in 4 h, hh's rule)
HH_CHATS = "hh.chats"                      # read new employer messages in the owner's hh chats (ADR 0034)
RAISE_HOLD = "hh.raise.hold_until"         # control flag: no raise look before this time (ISO, UTC), ADR 0041
HH_LOGIN_NOTED = "login.noted.hh.kz"       # control flag: when the owner last heard that hh signed the worker out
RAISE_NOTED = "hh.raise.check_noted"       # control flag "1": the owner heard about this captcha episode
RAISE_HOLD_H = 4                          # hours raising waits after hh asked for a captcha
RAISE_EVERY = timedelta(hours=4, minutes=1)  # hh frees a resume this long after its raise (a minute of margin)
RAISE_GAP_MIN = 25                         # at least this long between two raise attempts (ADR 0039): with the
#                                            15-minute apply tick, every other tick, about 30 minutes
UNIT_JOBS = "SELECT id, state FROM jobs WHERE id >= ? AND id < ? ORDER BY rowid"
WEB_SCAN_URLS = {"hh": hh_search_urls}
WEB_SCAN_PARSERS = {"hh": parse_hh_search}


@dataclass
class SourceResult:
    source: str
    status: str
    fetched: int = 0
    new: int = 0
    kept: int = 0
    dropped: int = 0
    closed: int = 0
    protected: int = 0
    errors: list[str] = field(default_factory=list)


class Collector:
    def __init__(
        self,
        conn: sqlite3.Connection,
        clock: Clock,
        cfg: AppConfig,
        http: Http,
        notifier: Notifier,
        registry: dict[str, type] | None = None,
    ):
        self.conn = conn
        self.clock = clock
        self.cfg = cfg
        self.http = http
        self.notifier = notifier
        self.registry = registry or SOURCES
        self.pool = ProtectedPool(cfg.protected)
        self._boards: dict = {}             # job boards asked for deep links in this run (ADR 0042)

    def run(self, only: list[str] | None = None) -> list[SourceResult]:
        if control.is_paused(self.conn):
            log.info("paused; collect skipped")
            return []
        run_id = control.start_run(self.conn, self.clock, "run collect")
        self.sweep_discovered()
        results: list[SourceResult] = []
        status = "ok"
        try:
            for name, scfg in self.cfg.sources.sources.items():
                if only and name not in only:
                    continue
                if not only and not (scfg.enabled and scfg.engine == "python"):
                    continue
                if control.is_paused(self.conn):
                    status = "stopped"
                    break
                results.append(self._run_source(name))
        except Exception:
            status = "failed"
            raise
        finally:
            control.finish_run(self.conn, self.clock, run_id, status, {r.source: r.status for r in results})
        return results

    def ingest_postings(self, source: str, postings: list[Posting]) -> SourceResult:
        """Postings found elsewhere (job-alert e-mails, S5) go through the same prefilter and dedupe."""
        started = iso(self.clock.now())
        res = SourceResult(source, "ok", fetched=len(postings))
        for p in postings:
            self._ingest(p, res)
        self._record_run(res, started)
        return res

    # --- one source ----------------------------------------------------------------------

    def _run_source(self, name: str) -> SourceResult:
        started = iso(self.clock.now())
        cls = self.registry.get(name)
        if cls is None:
            res = SourceResult(name, "error", errors=[f"unknown source {name!r}"])
            self._record_run(res, started)
            return res
        scfg = self.cfg.sources.sources[name]
        if scfg.params.get("via") == "worker":
            return self._queue_web_scan(name, dict(scfg.params), started)
        companies = (
            [c for c in self.cfg.companies.companies if c.ats == name and c.enabled] if name in ATS_SOURCES else []
        )
        res = SourceResult(name, "ok")

        def sink(batch: list[Posting]) -> None:
            # Known jobs only get last_seen: one query and one transaction for the whole board, not one
            # per job (greenhouse: ~15 000 known jobs a run took 15 of 18 minutes, 2026-12-04).
            known = self._known_ids([p.id for p in batch])
            if known:
                now = iso(self.clock.now())
                with tx(self.conn):
                    self.conn.executemany("UPDATE jobs SET last_seen = ? WHERE id = ?", [(now, i) for i in known])
            for p in batch:
                if p.id not in known:
                    self._ingest(p, res)

        ctx = SourceContext(params=dict(scfg.params), companies=companies, cursors=self._cursors(name), sink=sink)
        try:
            outcome: FetchOutcome = cls().fetch(self.http, ctx)
        except Exception as e:  # a source bug must not stop the run
            outcome = FetchOutcome(errors=[f"{type(e).__name__}: {str(e)[:200]}"])
        for p in outcome.postings:          # a source that did not use units / the sink
            self._ingest(p, res)
        res.status, res.fetched, res.errors = outcome.status, outcome.fetched, outcome.blocked + outcome.errors
        for unit, ids in outcome.complete_ids.items():
            res.closed += self._close_missing(unit, ids)
        self._save_cursors(name, ctx.cursors)
        self._record_run(res, started)
        self._health(name)
        log.info("source done", extra={"data": res.__dict__})
        return res

    def _queue_web_scan(self, name: str, params: dict, started: str) -> SourceResult:
        """A board whose API refuses the VM (hh: 403) is read by the laptop worker in its logged-in
        browser: queue the search pages once per hour; the pages come back to ingest_web_scan()."""
        from .queue import Queue

        urls = WEB_SCAN_URLS[name](params) if name in WEB_SCAN_URLS else []
        res = SourceResult(name, "ok" if urls else "error",
                           errors=[] if urls else [f"{name}: no worker scan for this source"])
        if urls:
            # An older scan of this source still waiting is the same search: the new one replaces it.
            self.conn.execute(
                "UPDATE tasks SET status = 'dead', last_error = 'superseded by a newer scan', updated_at = ? "
                "WHERE type = ? AND status = 'pending' AND json_extract(payload_json, '$.source') = ?",
                (iso(self.clock.now()), WEB_SCAN, name))
            if name == "hh" and params.get("read_chats", True):
                hour = self.clock.now().strftime("%Y-%m-%dT%H")
                Queue(self.conn, self.clock, self.cfg.settings.queue).enqueue(
                    HH_CHATS, {"platform": "hh"}, idempotency_key=f"{HH_CHATS}:{hour}", max_attempts=1)
            hour = self.clock.now().strftime("%Y-%m-%dT%H")
            Queue(self.conn, self.clock, self.cfg.settings.queue).enqueue(
                WEB_SCAN, {"source": name, "platform": name, "urls": urls},
                idempotency_key=f"{WEB_SCAN}:{name}:{hour}", max_attempts=1)
        self._record_run(res, started)
        return res

    def ingest_web_scan(self, source: str, pages: list[dict]) -> SourceResult:
        """Search pages the worker read: parse each, then the usual prefilter and dedupe."""
        from ..adapters.http import FetchError

        postings: list[Posting] = []
        errors: list[str] = []
        for p in pages:
            if p.get("error"):
                errors.append(f"{p.get('url')}: {p['error']}"[:300])
                continue
            try:
                postings += WEB_SCAN_PARSERS[source](p.get("html") or "", p.get("url") or "")
            except (FetchError, ValueError, KeyError) as e:
                errors.append(f"{p.get('url')}: {e}"[:300])
        res = self.ingest_postings(source, postings) if postings else SourceResult(source, "ok")
        if errors:
            res.errors += errors
            res.status = "partial" if postings else ("blocked" if any("captcha" in e or "login" in e
                                                                       for e in errors) else "error")
            self._record_run(res, iso(self.clock.now()))
            self._health(source)
        return res

    def _known_ids(self, ids: list[str]) -> set[str]:
        out: set[str] = set()
        for i in range(0, len(ids), 500):              # SQLite's parameter limit
            chunk = ids[i:i + 500]
            marks = ", ".join("?" for _ in chunk)
            out |= {r[0] for r in self.conn.execute(f"SELECT id FROM jobs WHERE id IN ({marks})", chunk)}
        return out

    def _ingest(self, p: Posting, res: SourceResult) -> None:
        p.title = " ".join((p.title or "").split())
        p.company = " ".join((p.company or "").split())
        if not p.url or not p.title:
            return
        now = iso(self.clock.now())
        if self.conn.execute("SELECT 1 FROM jobs WHERE id = ?", (p.id,)).fetchone():
            with tx(self.conn):
                self.conn.execute("UPDATE jobs SET last_seen = ? WHERE id = ?", (now, p.id))
            return
        res.new += 1
        if p.description_html and not p.description:
            p.description = T.html_to_text(p.description_html, unescape_first=True)
        d = decide(p, self.cfg.filters, self.cfg.policy.work_authorized_countries)
        fp = T.fingerprint(p.company, p.title, p.location)
        data = {
            "description": T.clip(p.description, DESCRIPTION_CHARS),
            "remote_text": p.remote,
            "extra": p.extra,
            **d.signals,
        }
        create_entity(
            self.conn,
            self.clock,
            "job",
            p.id,
            actor="collect",
            columns={
                "source": p.source,
                "kind": p.kind,
                "company": p.company,
                "title": p.title,
                "url": p.url,
                "location": p.location,
                "country": p.country,
                "posted_at": p.posted_at,
                "fingerprint": fp,
                "last_seen": now,
            },
            data=data,
        )
        if not d.keep:
            self._drop(p.id, "discovered", d.rule or "prefilter", d.matched)
            res.dropped += 1
            return
        transition(self.conn, self.clock, "job", p.id, "prefiltered", actor="collect")
        if self._dedupe(p, fp):
            res.dropped += 1
            return
        if self._deep_link(p):
            res.dropped += 1
            return
        res.kept += 1
        entry = self.pool.match(p.company, p.url, p.source, p.source_job_id)
        if entry:
            with tx(self.conn):
                self.conn.execute("UPDATE jobs SET protected = 1 WHERE id = ?", (p.id,))
            res.protected += 1
            self.notifier.send(
                f"🛡 Protected: {p.company} — {p.title}\n{p.location or ''}\n{p.url}\n"
                f"Причина: {entry.reason}. Автоматически не подаём: разметка и карточка придут отдельно."
            )

    def _deep_link(self, p: Posting) -> bool:
        """The job's application page on the employer's side: for an aggregator the worker cannot apply through
        (himalayas, jobicy, ADR 0042) and behind arbeitnow's «Apply» link (ADR 0046). True when that page is a job
        already collected: this one is dropped."""
        scfg = self.cfg.sources.sources.get(p.source)
        if scfg is not None and not scfg.params.get("deep_link", True):
            return False
        if p.source == "arbeitnow":
            url = deeplink.employer_link(self.http, p.url, self._boards)
        elif p.source == "hn":                  # the post's own apply link (ADR 0047)
            url = (p.extra or {}).get("apply_url")
        elif p.source in deeplink.SOURCES:
            url = deeplink.find(self.http, p.company, p.title, p.description, p.url, self._boards)
        else:
            return False
        if url is None:
            return False
        other = self.conn.execute("SELECT id FROM jobs WHERE url = ? AND id != ?", (url, p.id)).fetchone()
        if other is not None:
            self._drop(p.id, "prefiltered", "duplicate", None, duplicate_of=other["id"])
            return True
        with tx(self.conn):
            self.conn.execute("UPDATE jobs SET url = ?, data_json = json_set(data_json, '$.listing_url', ?) "
                              "WHERE id = ?", (url, p.url, p.id))
        p.url = url
        return False

    def sweep_discovered(self) -> int:
        """A crash between creating a job and prefiltering it leaves it in `discovered`, and the next
        run sees its id as already known. Finish those here, from what was stored."""
        rows = self.conn.execute("SELECT * FROM jobs WHERE state = 'discovered' AND drop_rule IS NULL").fetchall()
        for r in rows:
            data = json.loads(r["data_json"] or "{}")
            p = Posting(source=r["source"], kind=r["kind"], source_job_id=r["id"].split(":", 1)[-1],
                        company=r["company"] or "", title=r["title"] or "", url=r["url"] or "",
                        description=data.get("description") or "", location=r["location"], country=r["country"],
                        remote=data.get("remote_text"), posted_at=r["posted_at"])
            d = decide(p, self.cfg.filters, self.cfg.policy.work_authorized_countries)
            if not d.keep:
                self._drop(r["id"], "discovered", d.rule or "prefilter", d.matched)
                continue
            transition(self.conn, self.clock, "job", r["id"], "prefiltered", expected="discovered", actor="collect",
                       data={"swept": True})
            self._dedupe(p, r["fingerprint"])
        return len(rows)

    REFILTER_RULES = ("title_not_eng", "title_excluded", "text_excluded", "location_ru_by", "no_sponsorship")

    def refilter_dropped(self, days: int = 30) -> int:
        """Run the current filters again over jobs the prefilter dropped in the last `days` (the owner,
        2026-12-06: widened filters must reach jobs already dropped). A job they now keep goes back to
        `prefiltered` and on to labeling; duplicates and closed jobs are left alone."""
        since = iso(self.clock.now() - timedelta(days=days))
        rows = self.conn.execute(
            "SELECT j.id, j.source, j.kind, j.company, j.title, j.url, j.location, j.country, j.posted_at, "
            "j.fingerprint, j.data_json, (SELECT json_extract(e.data_json, '$.rule') FROM events e "
            "WHERE e.entity = 'job' AND e.entity_id = j.id AND e.to_state = 'dropped' ORDER BY e.id DESC LIMIT 1) "
            "rule FROM jobs j WHERE j.state = 'dropped' AND j.created_at >= ?", (since,)).fetchall()
        back = 0
        for r in rows:
            if r["rule"] not in self.REFILTER_RULES:
                continue
            data = json.loads(r["data_json"] or "{}")
            src, _, sid = r["id"].partition(":")
            p = Posting(source=r["source"] or src, kind=r["kind"] or "ats", source_job_id=sid,
                        company=r["company"] or "", title=r["title"] or "", url=r["url"] or "",
                        description=data.get("description") or "", location=r["location"], country=r["country"],
                        remote=data.get("remote_text"), posted_at=r["posted_at"])
            if not decide(p, self.cfg.filters, self.cfg.policy.work_authorized_countries).keep:
                continue
            transition(self.conn, self.clock, "job", r["id"], "prefiltered", expected="dropped", actor="collect",
                       data={"refilter": True})
            if not self._dedupe(p, r["fingerprint"] or T.fingerprint(p.company, p.title, p.location)):
                back += 1
        return back

    def _drop(
        self, job_id: str, expected: str, rule: str, matched: str | None, duplicate_of: str | None = None
    ) -> None:
        transition(
            self.conn,
            self.clock,
            "job",
            job_id,
            "dropped",
            expected=expected,
            actor="collect",
            data={"rule": rule, "matched": matched, "duplicate_of": duplicate_of},
        )
        with tx(self.conn):
            self.conn.execute(
                "UPDATE jobs SET drop_rule = ?, duplicate_of = ? WHERE id = ?", (rule, duplicate_of, job_id)
            )

    def _dedupe(self, p: Posting, fp: str) -> bool:
        """Keep one copy per fingerprint; an ATS record beats an aggregator, which beats a community
        post. Returns True if the new posting was dropped as a duplicate."""
        if not T.norm_company(p.company):
            return False  # no company (e.g. a Telegram post): the fingerprint is too weak to merge on
        if p.kind != "ats":
            # An aggregator's copy of a job the company's own ATS board already gave us: the same company
            # and title is the same job, whatever the location says (jobicy "EMEA, LATAM, Canada, USA" vs
            # Greenhouse "Home based - EMEA") and whatever was decided about it (skipped stays skipped).
            prefix = fp.rsplit("|", 1)[0] + "|"
            ats = self.conn.execute(
                "SELECT id FROM jobs WHERE kind = 'ats' AND id != ? AND substr(fingerprint, 1, ?) = ? "
                "AND state != 'closed' ORDER BY created_at LIMIT 1", (p.id, len(prefix), prefix)).fetchone()
            if ats is not None:
                self._drop(p.id, "prefiltered", "duplicate", None, duplicate_of=ats["id"])
                return True
        marks = ", ".join("?" for _ in LIVE_STATES)
        row = self.conn.execute(
            f"SELECT id, kind, state, digested_at FROM jobs WHERE fingerprint = ? AND id != ? AND state IN ({marks}) "
            "ORDER BY created_at LIMIT 1",
            (fp, p.id, *LIVE_STATES),
        ).fetchone()
        if row is None:
            return False
        new_better = KIND_RANK[p.kind] < KIND_RANK.get(row["kind"], 9)
        if new_better and row["state"] == "prefiltered" and row["digested_at"] is None:
            self._drop(row["id"], "prefiltered", "duplicate", None, duplicate_of=p.id)
            return False
        self._drop(p.id, "prefiltered", "duplicate", None, duplicate_of=row["id"])
        return True

    def _close_missing(self, unit: str, present: set[str]) -> int:
        """A complete board no longer lists these jobs: they closed."""
        prefix = unit + ":"
        # dropped stays dropped (it can only go back through refilter_dropped), never closed per run
        terminal = states.terminal_states(states.JOB) | {"dropped"}
        # A key range, not LIKE: "_" and "%" in a unit name (acme_inc) must not match other units' ids; and not
        # substr(id): that read the whole table once per board, over half the CPU of a Greenhouse run (2026-12-22).
        rows = self.conn.execute(UNIT_JOBS, (prefix, unit + ";")).fetchall()          # ";" follows ":"
        n = 0
        for r in rows:
            if r["id"] not in present and r["state"] not in terminal:
                transition(self.conn, self.clock, "job", r["id"], "closed", expected=r["state"], actor="collect")
                n += 1
        return n

    # --- bookkeeping ---------------------------------------------------------------------

    def _cursors(self, source: str) -> dict[str, str]:
        rows = self.conn.execute("SELECT key, value FROM source_cursors WHERE source = ?", (source,)).fetchall()
        return {r["key"]: r["value"] for r in rows}

    def _save_cursors(self, source: str, cursors: dict[str, str]) -> None:
        with tx(self.conn):
            for k, v in cursors.items():
                self.conn.execute(
                    "INSERT INTO source_cursors(source, key, value) VALUES (?, ?, ?) "
                    "ON CONFLICT(source, key) DO UPDATE SET value = excluded.value",
                    (source, k, str(v)),
                )

    def _record_run(self, r: SourceResult, started: str) -> None:
        with tx(self.conn):
            self.conn.execute(
                "INSERT INTO source_runs(source, started_at, finished_at, status, fetched, new, kept, dropped, closed, "
                "error) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    r.source,
                    started,
                    iso(self.clock.now()),
                    r.status,
                    r.fetched,
                    r.new,
                    r.kept,
                    r.dropped,
                    r.closed,
                    json.dumps(r.errors[:5], ensure_ascii=False) if r.errors else None,
                ),
            )

    def _health(self, source: str) -> None:
        """A block (401/403/429, captcha, robots) alerts at once (CLAUDE.md: stop and notify the owner);
        plain errors alert after N consecutive non-ok runs. Each alerts once, and once on recovery."""
        last2 = self.conn.execute("SELECT status, error FROM source_runs WHERE source = ? ORDER BY id DESC LIMIT 2",
                                  (source,)).fetchall()
        if last2 and last2[0]["status"] == "blocked" and (len(last2) == 1 or last2[1]["status"] != "blocked"):
            self.notifier.send(f"⛔ Источник {source} заблокировал запросы (403/429/капча/robots): остановлен до "
                               f"следующего запуска, ничего не обходим.\n{(last2[0]['error'] or '')[:500]}")
            return
        n = self.cfg.sources.health_alert_after
        rows = self.conn.execute(
            "SELECT status, error FROM source_runs WHERE source = ? ORDER BY id DESC LIMIT ?", (source, n + 1)
        ).fetchall()
        bad = [r["status"] not in ("ok", "skipped") for r in rows]
        if len(bad) >= n and all(bad[:n]) and (len(bad) == n or not bad[n]):
            err = rows[0]["error"] or ""
            self.notifier.send(f"Источник {source}: {n} запуска подряд со статусом {rows[0]['status']}.\n{err[:500]}")
        elif len(bad) == n + 1 and not bad[0] and all(bad[1:]):
            self.notifier.send(f"Источник {source} снова работает.", silent=True)


def queue_raise(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig) -> bool:
    """«Поднять в поиске» on the owner's hh resumes, on hh's own clock (ADR 0039). hh counts four hours per resume from
    that resume's last raise, and the resumes were raised at different times, so the worker looks about every half
    hour: a page load when nothing is free, a click on each resume that is. It used to be one attempt per 4-hour UTC
    window, queued whenever `collect` reached hh: an attempt a few minutes before hh allowed it raised nothing and used
    the window up (2026-12-12: 0 raised at 04:21 and 12:31, 8 h 12 min between two real raises). One attempt waits for
    the worker at a time, so a laptop that sleeps does not collect a queue of them. Called by `run apply`, every
    15 minutes; True when an attempt was queued."""
    from .queue import Queue

    scfg = cfg.sources.sources.get("hh")
    if scfg is None or not scfg.enabled or not scfg.params.get("raise_resumes", True) or control.is_paused(conn):
        return False
    now = clock.now()
    if (control.get_flag(conn, RAISE_HOLD, "") or "") > iso(now):    # hh asked for a captcha: raising waits (ADR 0041)
        return False
    if conn.execute("SELECT 1 FROM tasks WHERE type = ? AND status IN ('pending', 'running') LIMIT 1",
                    (HH_RAISE,)).fetchone():
        return False
    last = conn.execute("SELECT MAX(created_at) FROM tasks WHERE type = ?", (HH_RAISE,)).fetchone()[0] or ""
    if last > iso(now - timedelta(minutes=RAISE_GAP_MIN)) and not _raise_due(conn, now, last):
        return False
    key = f"hh.raise:{now:%Y-%m-%dT%H:%M}"             # an external action: its key is reserved before the task exists
    if not control.SideEffects(conn, clock).plan(key, "hh_raise", {"at": key}):
        return False
    Queue(conn, clock, cfg.settings.queue).enqueue(
        HH_RAISE, {"platform": "hh", "key": key}, idempotency_key=key, max_attempts=1)
    return True


def _raise_due(conn: sqlite3.Connection, now: datetime, last: str) -> bool:
    """hh frees a resume RAISE_EVERY after its own last raise. True when such a moment has passed and no look was queued
    since: without this the next look could come half an hour late (2026-12-15, ADR 0045)."""
    rows = conn.execute("SELECT ts, data_json FROM events WHERE entity = 'hh' AND entity_id = 'resumes' AND "
                        "kind = 'raised' AND ts > ?", (iso(now - RAISE_EVERY - timedelta(hours=1)),)).fetchall()
    return any(json.loads(data or "{}").get("raised")
               and last < iso(parse_iso(ts) + RAISE_EVERY) <= iso(now)
               for ts, data in rows)


def hold_raise(conn: sqlite3.Connection, clock: Clock, notifier: Notifier | None, raised: int | None) -> None:
    """hh moved the worker's tab to «Подтвердите, что вы не робот» after a raise click (seen 2026-12-13 at 12:40, 13:00
    and 13:31; the old loop took it for the end of the list and counted each click as a raise). CLAUDE.md: a captcha
    stops the platform and the owner is told, nothing is bypassed. Raising waits RAISE_HOLD_H hours (ADR 0041). The
    owner hears once per episode, not at every look; the first look that raises something again ends the episode."""
    control.set_flag(conn, clock, RAISE_HOLD, iso(clock.now() + timedelta(hours=RAISE_HOLD_H)), actor="worker")
    if control.get_flag(conn, RAISE_NOTED, "") == "1":
        return
    control.set_flag(conn, clock, RAISE_NOTED, "1", actor="worker")
    if notifier is not None:
        done = f" До проверки поднято: {raised}." if raised else ""
        notifier.send("🧩 hh просит подтвердить, что ты не робот, когда воркер жмёт «Поднять в поиске»." + done
                      + f" Ничего не обхожу: подъём на паузе на {RAISE_HOLD_H} ч. Резюме можно поднять руками "
                      "(hh.kz → «Мои резюме»); hh там же предлагает своего бота-подъёмщика: кнопка «Пусть поднимает "
                      "бот» после ручного подъёма.")


def note_hh_login(conn: sqlite3.Connection, clock: Clock, notifier: Notifier | None, error: str) -> None:
    """hh signed the worker out (seen 2026-12-15): resumes are not raised, chats are not read and nothing can be sent
    until the owner signs in, so the owner hears it, once a day while it lasts (ADR 0048). An `error` without the
    sign-in clears the mark only when the page was really read, which is an empty error."""
    if not error:
        if control.get_flag(conn, HH_LOGIN_NOTED, ""):
            control.set_flag(conn, clock, HH_LOGIN_NOTED, "", actor="worker")
        return
    if not error.startswith("sign in to hh needed"):
        return
    last = control.get_flag(conn, HH_LOGIN_NOTED, "") or ""
    if last and last >= iso(clock.now() - timedelta(hours=24)):
        return
    if notifier is not None and notifier.send(
            "🔑 hh вышел из аккаунта в браузере воркера: резюме не поднимаются, чаты не читаются, отклики не уходят.\n"
            "Войди на ноутбуке, PowerShell в папке проекта, по очереди:\n"
            "Disable-ScheduledTask jobpipe-worker; Stop-ScheduledTask jobpipe-worker\n"
            ".venv\\Scripts\\jobpipe worker --login hh --login-url https://hh.kz/account/login\n"
            "Enable-ScheduledTask jobpipe-worker; Start-ScheduledTask jobpipe-worker"):
        control.set_flag(conn, clock, HH_LOGIN_NOTED, iso(clock.now()), actor="worker")


def end_raise_episode(conn: sqlite3.Connection, clock: Clock) -> None:
    """A look raised something: hh lets the worker through again, the next captcha is news again."""
    if control.get_flag(conn, RAISE_NOTED, "") == "1":
        control.set_flag(conn, clock, RAISE_NOTED, "", actor="worker")
