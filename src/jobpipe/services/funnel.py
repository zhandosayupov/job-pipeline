"""`jobpipe funnel` and `jobpipe jobs regate`: what gets answers, and the backlog under the gates.

funnel: every sent application, grouped by one dimension at a time (platform, track, level, legal
points, required years, score band, posting age when sent, resume variant). Per group: sent, any
reply from a person (replied / screening / interview / offer), rejected, silent (applied / ghosted),
and confirmed: the company's side shows the application arrived (an "application received" mail, or
any reply or rejection). A low confirmed share means the submits themselves fail, and no targeting
change will fix that. Applications in submit_unknown (the worker could not tell whether the submit
went through) are not counted as sent or in any rate; their number is printed on its own line. It
reads only the local database, prints counts and nothing personal, and answers the question "which
kind of application is worth sending" from the owner's own data, not from advice.

regate: jobs labeled before the hard gates existed (label.senior_tracks, label.min_legal,
filters.max_required_years) are still on the shortlist. regate moves the ones that fail a gate,
have no application and are not protected to `skipped`, with the gate in the label. `--dry-run`
only counts.
"""
from __future__ import annotations

import json
import sqlite3
from collections import defaultdict
from dataclasses import dataclass, field
from datetime import datetime

from ..clock import Clock
from ..config.settings import AppConfig
from . import text as T
from .events import transition
from .label import gate
from .prefilter import first_match

SENT = ("applied", "replied", "screening", "interview", "offer", "rejected", "ghosted")
UNKNOWN = "submit_unknown"   # never counted as sent; see submit_unknown()
ANSWERED = ("replied", "screening", "interview", "offer")
DIMENSIONS = ("platform", "track", "level", "legal", "years", "score", "age", "variant", "country", "delivery")


def _band(v: int | None, edges: tuple[int, ...], unit: str = "") -> str:
    if v is None:
        return "?"
    lo = 0
    for e in edges:
        if v < e:
            return f"{lo}{unit}" if lo == e - 1 else f"{lo}-{e - 1}{unit}"
        lo = e
    return f"{lo}+{unit}"


def _sent_at(conn: sqlite3.Connection, app_id: str) -> str | None:
    r = conn.execute("SELECT MIN(ts) FROM events WHERE entity = 'application' AND entity_id = ? "
                     "AND to_state IN ('submitting', 'applied')", (app_id,)).fetchone()
    return r[0] if r else None


def _acked(conn: sqlite3.Connection) -> set[str]:
    """Applications with an "application received" mail in their conversation (triage category ack)."""
    return {r[0] for r in conn.execute(
        "SELECT DISTINCT c.application_id FROM messages m JOIN conversations c ON c.id = m.conversation_id "
        "WHERE m.category = 'ack' AND c.application_id IS NOT NULL").fetchall()}


def delivery(state: str, acked: bool) -> str:
    """For a sent application: confirmed when the company's side shows it arrived, else unconfirmed."""
    return "confirmed" if acked or state in (*ANSWERED, "rejected") else "unconfirmed"


def submit_unknown(conn: sqlite3.Connection) -> int:
    """Applications whose submit outcome is unknown: reported apart, never counted as sent."""
    return conn.execute("SELECT COUNT(*) FROM applications WHERE state = ?", (UNKNOWN,)).fetchone()[0]


def _age_days(posted: str | None, sent: str | None) -> int | None:
    if not posted or not sent:
        return None
    try:
        a = datetime.fromisoformat(posted.replace("Z", "+00:00"))
        b = datetime.fromisoformat(sent.replace("Z", "+00:00"))
    except ValueError:
        return None
    if a.tzinfo is None or b.tzinfo is None:
        a, b = a.replace(tzinfo=None), b.replace(tzinfo=None)
    return max(0, int((b - a).total_seconds() // 86400))


def group_key(dim: str, row: sqlite3.Row, conn: sqlite3.Connection, acked: set[str] | None = None) -> str:
    from .apply import platform_of

    if dim == "delivery":
        return delivery(row["state"], row["aid"] in (acked or set()))
    data = json.loads(row["jdata"] or "{}")
    lab = data.get("label") or {}
    if dim == "platform":
        return platform_of(row["url"], row["source"]) or "?"
    if dim in ("track", "level"):
        return lab.get(dim) or "?"
    if dim == "variant":
        return lab.get("resume_variant") or "?"
    if dim == "legal":
        return _band((lab.get("breakdown") or {}).get("legal"), (9, 12, 16, 22))
    if dim == "score":
        return _band(lab.get("score"), (50, 60, 70, 80))
    if dim == "years":
        years = data.get("req_years")
        if years is None and data.get("description"):
            years = T.required_years(data["description"])
        return "none" if years is None else _band(years, (3, 4, 5, 7), " y")
    if dim == "age":
        return _band(_age_days(row["posted_at"], _sent_at(conn, row["aid"])), (4, 8, 15, 31), " d")
    if dim == "country":
        return (row["country"] or "?").upper()
    raise ValueError(f"unknown dimension {dim!r}")


@dataclass
class Group:
    sent: int = 0
    answered: int = 0
    rejected: int = 0
    silent: int = 0
    confirmed: int = 0


def funnel(conn: sqlite3.Connection, dims: tuple[str, ...] = DIMENSIONS) -> dict[str, dict[str, Group]]:
    rows = conn.execute(
        "SELECT a.id AS aid, a.state, j.url, j.source, j.country, j.posted_at, j.data_json AS jdata "
        f"FROM applications a JOIN jobs j ON j.id = a.job_id WHERE a.state IN ({','.join('?' * len(SENT))})",
        SENT).fetchall()
    acked = _acked(conn)
    out: dict[str, dict[str, Group]] = {}
    for dim in dims:
        groups: dict[str, Group] = defaultdict(Group)
        for r in rows:
            g = groups[group_key(dim, r, conn, acked)]
            g.sent += 1
            if delivery(r["state"], r["aid"] in acked) == "confirmed":
                g.confirmed += 1
            if r["state"] in ANSWERED:
                g.answered += 1
            elif r["state"] == "rejected":
                g.rejected += 1
            else:
                g.silent += 1
        out[dim] = dict(groups)
    return out


def render(result: dict[str, dict[str, Group]], unknown: int = 0) -> str:
    lines: list[str] = []
    for dim, groups in result.items():
        lines.append(f"\n{dim}")
        lines.append(f"  {'group':14} {'sent':>5} {'answer':>7} {'reject':>7} {'silent':>7} {'confirmed':>9}")
        for key, g in sorted(groups.items(), key=lambda kv: -kv[1].sent):
            pct = f"{100 * g.answered / g.sent:.0f}%" if g.sent else "-"
            lines.append(f"  {key[:14]:14} {g.sent:5} {g.answered:4} {pct:>3} {g.rejected:6} {g.silent:7} "
                         f"{g.confirmed:9}")
    groups = next(iter(result.values()), {})
    total = sum(g.sent for g in groups.values())
    confirmed = sum(g.confirmed for g in groups.values())
    lines.insert(0, f"sent applications: {total} (answer = a reply from a person, screening, interview or offer)")
    lines.insert(1, f"delivery confirmed: {confirmed} of {total} sent (an \"application received\" mail, a reply "
                    "or a rejection)")
    lines.insert(2, f"submit_unknown: {unknown} (the worker could not tell whether the submit went through; "
                    "not counted above)")
    return "\n".join(lines)


@dataclass
class RegateResult:
    checked: int = 0
    skipped: int = 0
    reasons: dict[str, int] = field(default_factory=dict)


def regate(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, dry_run: bool = False) -> RegateResult:
    lc, f = cfg.settings.label, cfg.filters
    res = RegateResult()
    rows = conn.execute(
        "SELECT j.id, j.title, j.company, j.data_json FROM jobs j WHERE j.state = 'shortlisted' AND j.protected = 0 "
        "AND NOT EXISTS (SELECT 1 FROM applications a WHERE a.job_id = j.id AND a.state != 'withdrawn')").fetchall()
    for r in rows:
        data = json.loads(r["data_json"] or "{}")
        lab = data.get("label") or {}
        if not lab.get("breakdown"):
            continue
        res.checked += 1
        reason = gate(lab, lc)
        if reason is None and f.max_required_years is not None:
            years = data.get("req_years")
            if years is None and data.get("description"):
                years = T.required_years(data["description"])
            if years is not None and years > f.max_required_years and \
                    not first_match(f.years_exceptions, f"{r['title'] or ''}\n{r['company'] or ''}"):
                reason = f"years:{years}"
        if reason is None:
            continue
        kind = reason.split(":")[0]
        res.reasons[kind] = res.reasons.get(kind, 0) + 1
        res.skipped += 1
        if dry_run:
            continue
        lab["gate"] = reason
        data["label"] = lab
        conn.execute("UPDATE jobs SET data_json = ? WHERE id = ?", (json.dumps(data, ensure_ascii=False), r["id"]))
        transition(conn, clock, "job", r["id"], "skipped", expected="shortlisted", actor="regate",
                   data={"gate": reason})
    return res
