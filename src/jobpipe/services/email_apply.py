"""An application sent by e-mail (ADR 0047). The queue runner on the VM sends it; the browser worker is not involved.

At most once twice over: the application's own submit key, reserved before the task exists, and a key per address,
reserved just before sending. Nothing in the message is new: the truth-gated letter, the tailored CV, the profile.
"""
from __future__ import annotations

import json
import re
import sqlite3
from pathlib import Path

from ..adapters.inbox.smtp import build_application
from . import app_data, control
from .events import transition

EMAIL = "apply.email"
PLATFORM = "email"


def address_of(job: sqlite3.Row) -> tuple[str, bool] | None:
    """(address, plain) when this job is applied to by e-mail."""
    if "news.ycombinator.com/item" not in (job["url"] or ""):
        return None
    extra = (json.loads(job["data_json"] or "{}").get("extra")) or {}
    address = extra.get("apply_email")
    return (address, bool(extra.get("email_plain"))) if address else None


def compose(conn: sqlite3.Connection, kb, app_id: str, from_addr: str):
    job = conn.execute("SELECT j.* FROM jobs j JOIN applications a ON a.job_id = j.id WHERE a.id = ?",
                       (app_id,)).fetchone()
    arts = app_data.load(conn, app_id).artifacts
    target = address_of(job)
    if target is None or not arts.get("pdf"):
        raise ValueError("no address or no PDF CV")
    p = kb.profile
    letter = Path(arts["letter"]).read_text(encoding="utf-8").strip() if arts.get("letter") else ""
    body = "\n\n".join(filter(None, [
        "Hello,", letter or f"I am applying for the {job['title']} role. My CV is attached.",
        "I found the position in the Hacker News «Who is hiring?» thread.".replace("«", '"').replace("»", '"'),
        "\n".join(filter(None, [p.name, p.email, p.phone, *p.links.values()]))]))
    return build_application(
        from_name=p.name, from_addr=from_addr, to_addr=target[0], body=body,
        subject=f"{job['title'][:90]} - {p.name} (via Hacker News)",
        pdf=Path(arts["pdf"]).read_bytes(), pdf_name=re.sub(r"[^\w.-]+", "_", f"{p.name}_CV") + ".pdf")


def send(conn: sqlite3.Connection, clock, kb, notifier, smtp_factory, side_effects, app_id: str,
         from_addr: str, guard) -> str:
    """"applied", "unknown", "failed" or "skipped". A failure before the message is handed over frees the keys."""
    row = conn.execute("SELECT a.state, a.idempotency_key, j.company, j.title, j.url FROM applications a "
                       "JOIN jobs j ON j.id = a.job_id WHERE a.id = ?", (app_id,)).fetchone()
    key = row["idempotency_key"]
    if row["state"] != "submitting" or side_effects.status(key) != "planned":
        return "skipped"                    # already decided: never a second message
    title = f"{row['company']} — {row['title']}"

    def nothing_went_out(why: str) -> str:
        side_effects.resolve(key, "reset", actor="apply")
        transition(conn, clock, "application", app_id, "apply_failed", expected="submitting", actor="apply",
                   data={"error": why[:300]})
        notifier.send(f"✉️ Письмо не отправлено: {title}\n{why[:200]}\n{row['url']}")
        return "failed"

    try:
        message = compose(conn, kb, app_id, from_addr)
        connection = smtp_factory()
    except control.Paused:
        raise
    except Exception as e:                  # no CV, no password, no connection: nothing was handed to the server
        return nothing_went_out(f"{type(e).__name__}: {e}")
    with connection as smtp:
        guard()
        address = message["To"]
        if not side_effects.plan(f"email:{address}", "email_address", {"app_id": app_id}):
            return nothing_went_out(f"на {address} уже писали: второй раз не пишу")
        try:
            smtp.send_message(message)
        except Exception as e:              # it may or may not have left
            side_effects.mark(f"email:{address}", "unknown")
            side_effects.mark(key, "unknown")
            transition(conn, clock, "application", app_id, "submit_unknown", expected="submitting", actor="apply",
                       data={"error": f"smtp: {type(e).__name__}"})
            notifier.send(f"❓ Письмо могло не уйти: {title} → {address}. Проверь «Отправленные» в Gmail.")
            return "unknown"
    side_effects.mark(f"email:{address}", "done")
    side_effects.mark(key, "done")
    transition(conn, clock, "application", app_id, "applied", expected="submitting", actor="apply",
               data={"by": "email"})
    notifier.send(f"✅ Письмо с CV отправлено: {title} → {address}\n{row['url']}")
    return "applied"
