"""Telegram cards for shortlisted jobs and what their buttons do (S2).

Callback data stays under Telegram's 64 bytes by using the jobs table rowid: `j:<action>:<rowid>`
for job cards and `r:<vote>:<rowid>` for label ratings.

Actions:
  go    create an application draft (idempotency key `apply:<company>:<job id>`); S3 tailors it
  skip  shortlisted -> skipped
  prot  add the company to protected.yaml and mark its live jobs protected
  draft (protected jobs only) same as go, but the application stays manual end to end
"""
from __future__ import annotations

import json
import random
import sqlite3
from pathlib import Path

from ..clock import Clock
from ..config.settings import AppConfig
from ..ports.notifier import Buttons, Notifier
from . import app_data
from . import protected as prot
from .app_data import ApplicationData
from .events import create_entity, record_event, transition
from .text import norm_company

TRACK_RU = {"hft": "HFT", "bigtech": "bigtech", "infra": "infra", "cpp": "C++", "backend": "backend",
            "local": "KZ", "other": "другое"}
VISA_RU = {"explicit": "виза ✓", "relocation_only": "релокация", "no": "без визы", "unknown": "виза ?"}
REMOTE_RU = {"kz": "remote из KZ ✓", "worldwide": "remote worldwide", "emea": "remote EMEA",
             "listed": "remote (страны списком)", "unknown": "", "n/a": "офис"}


def card_text(row: sqlite3.Row, label: dict) -> str:
    b = label.get("breakdown", {})
    lines = [
        ("🛡 " if row["protected"] else "") + f"{row['company']} — {row['title']}",
        " · ".join(x for x in (row["location"] or row["country"] or "", TRACK_RU.get(label.get("track"), ""),
                                VISA_RU.get(label.get("visa"), ""), REMOTE_RU.get(label.get("remote_scope"), ""))
                   if x),
        f"Оценка {label.get('score')}/100 (уровень {b.get('level')}, стек {b.get('stack')}, легальность "
        f"{b.get('legal')}, деньги {b.get('comp')}, свежесть {b.get('fresh')}) · {label.get('action')}",
    ]
    if label.get("reason"):
        lines.append(label["reason"])
    for key, title in (("visa_evidence", "Виза"), ("remote_evidence", "Remote")):
        if label.get(key):
            lines.append(f"{title}: «{label[key]}»")
    lines.append(row["url"] or "")
    return "\n".join(lines)


def card_buttons(rowid: int, is_protected: bool) -> Buttons:
    first = ("🛠 Подготовить черновик", f"j:draft:{rowid}") if is_protected else ("✅ В работу", f"j:go:{rowid}")
    return [[first], [("⏭ Пропустить", f"j:skip:{rowid}")]]   # protect: /protect only, never a button


def send_cards(conn: sqlite3.Connection, notifier: Notifier, job_ids: list[str], min_score: int,
               max_cards: int = 10) -> int:
    """Instant cards for protected jobs and those scoring >= min_score; each job at most once, and at
    most `max_cards` per run, best first (live: 210 cards in one run). The rest stay on the shortlist:
    /shortlist and the digest show them."""
    candidates = []
    for jid in job_ids:
        row = conn.execute("SELECT rowid, * FROM jobs WHERE id = ?", (jid,)).fetchone()
        if row is None or row["state"] != "shortlisted":
            continue
        data = json.loads(row["data_json"] or "{}")
        label = data.get("label") or {}
        if data.get("card_sent") or not (row["protected"] or (label.get("score") or 0) >= min_score):
            continue
        candidates.append(((label.get("score") or 0), bool(row["protected"]), jid, row, data, label))
    candidates.sort(key=lambda c: (c[0], c[1]), reverse=True)
    sent = 0
    for _score, _prot, jid, row, data, label in candidates[:max_cards]:
        if notifier.send(card_text(row, label), buttons=card_buttons(row["rowid"], bool(row["protected"]))):
            data["card_sent"] = True
            conn.execute("UPDATE jobs SET data_json = ? WHERE id = ?", (json.dumps(data, ensure_ascii=False), jid))
            sent += 1
    if len(candidates) > max_cards:
        notifier.send(f"…и ещё {len(candidates) - max_cards} вакансий в шортлисте без карточки: /shortlist",
                      silent=True)
    return sent


def handle_job_action(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, action: str, rowid: int) -> str:
    row = conn.execute("SELECT rowid, * FROM jobs WHERE rowid = ?", (rowid,)).fetchone()
    if row is None:
        return "Вакансия не найдена (возможно, удалена очисткой)."
    title = f"{row['company']} — {row['title']}"
    if action in ("go", "draft"):
        if row["state"] not in ("shortlisted", "labeled"):
            return f"{title}: сейчас в состоянии {row['state']}, в работу не беру."
        if row["protected"] and action == "go":
            return "Это protected-компания: только черновик вручную."
        key = f"apply:{norm_company(row['company']) or 'unknown'}:{row['id']}"
        app_id = f"app:{row['id']}"
        old = conn.execute("SELECT count(*) FROM applications WHERE job_id = ? AND state = 'withdrawn'",
                           (row["id"],)).fetchone()[0]
        if old:                                   # taken back with «Вернуть» before: a new attempt
            key, app_id = f"{key}:r{old}", f"{app_id}:r{old}"
        if conn.execute("SELECT 1 FROM applications WHERE idempotency_key = ?", (key,)).fetchone():
            return f"{title}: заявка уже создана."
        manual = bool(row["protected"]) or action == "draft"
        # «В работу» is the owner's one decision: CV and letter need no second approval (they still
        # pass the truth gate, and the submit still goes through decide_apply()).
        data = ApplicationData(manual=manual, **({} if manual else {"approved_cv": True}))
        create_entity(conn, clock, "application", app_id, actor="owner",
                      columns={"job_id": row["id"], "idempotency_key": key},
                      data=data.model_dump(exclude_unset=True))
        return (f"🛠 {title}: черновик готовлю, подашь сам." if manual
                else f"✅ {title}: в работе — CV, письмо и подача без тебя.")
    if action == "skip":
        if row["state"] != "shortlisted":
            return f"{title}: уже {row['state']}."
        transition(conn, clock, "job", row["id"], "skipped", expected="shortlisted", actor="owner")
        return f"⏭ {title}: пропущена."
    if action == "prot":
        if not (row["company"] or "").strip():      # an entry without a name would protect nothing
            return "У вакансии не указана компания. Добавь её сам: /protect <компания>."
        added = prot.protect(Path(cfg.paths.config_dir) / "protected.yaml", conn, clock, row["company"])
        return (f"🛡 {row['company']}: добавлена в protected." if added
                else f"🛡 {row['company']}: уже в protected.")
    return "Неизвестное действие."


# --- /todo: one decision at a time, in one message ------------------------------------------

UNDO_ACTIONS = {"go", "draft", "skip", "prot", "later"}


def _score_sql() -> str:
    return "CAST(COALESCE(json_extract(j.data_json, '$.label.score'), 0) AS INTEGER)"


def todo_rows(conn: sqlite3.Connection, cfg: AppConfig, protected: bool = False) -> list[sqlite3.Row]:
    """Shortlisted jobs that wait for the owner, no application yet, best first. Two separate queues:
    /todo holds the unprotected ones scoring between label.todo_min_score and the auto-approve threshold
    (higher ones go by themselves); /protected holds the protected companies, so they never get in the
    way of the main queue."""
    from .apply import platform_of

    auto = cfg.policy.auto_approve_min_score
    # NOT IN, not NOT EXISTS: applications has no index on job_id, so EXISTS read the whole table for every job
    # (1.2 GB of reads each time the dashboard was built, at the end of every command)
    rows = conn.execute(
        "SELECT j.rowid, j.* FROM jobs j WHERE j.state = 'shortlisted' AND "
        + (f"j.protected = 1 AND {_score_sql()} >= ? " if protected else f"j.protected = 0 AND {_score_sql()} >= ? ") +
        "AND j.id NOT IN (SELECT job_id FROM applications WHERE state != 'withdrawn') "
        f"ORDER BY COALESCE(json_extract(j.data_json, '$.later_at'), '') ASC, {_score_sql()} DESC, "
        "j.rowid", (cfg.settings.label.protected_min_score if protected
                    else cfg.settings.label.todo_min_score,)).fetchall()
    from ..clock import SystemClock
    from .apply import slots_left

    full: dict[str, bool] = {}
    out = []
    for r in rows:
        company = (r["company"] or "").strip().lower()
        if company not in full:
            left = slots_left(conn, SystemClock(), cfg, company)
            full[company] = left is not None and left <= 0
        if full[company]:
            continue            # its application limit is used up: not offered until the cooldown ends
        score = (json.loads(r["data_json"] or "{}").get("label") or {}).get("score") or 0
        goes_alone = (auto is not None and not r["protected"] and score >= auto
                      and platform_of(r["url"], r["source"]) in cfg.policy.apply_platforms)
        if not goes_alone:
            out.append(r)
    return out


def todo_card(conn: sqlite3.Connection, cfg: AppConfig, note: str = "",
              undo: tuple[str, int] | None = None, protected: bool = False) -> tuple[str, Buttons]:
    """The next decision as (text, buttons). `note` is the result of the previous tap, `undo` its
    (action, rowid) for the «Вернуть» button. Every button keeps the owner in this one message."""
    rows = todo_rows(conn, cfg, protected)
    t = "tp" if protected else "t"
    undo_row = [[("↩️ Вернуть", f"u:{undo[0]}:{undo[1]}")]] if undo else []
    head = (note + "\n\n") if note else ""
    if not rows:
        return head + ("✅ Protected-вакансий в очереди нет." if protected
                       else "✅ Решать нечего: все вакансии разобраны."), undo_row
    row = rows[0]
    label = json.loads(row["data_json"] or "{}").get("label") or {}
    heading = "🛡 Protected ждут решения" if protected else "🗂 Ждут решения"
    text = f"{head}{heading}: {len(rows)}\n\n" + card_text(row, label)
    btns = [[(("🛠 Черновик" if row["protected"] else "✅ В работу"),
              f"{t}:{'draft' if row['protected'] else 'go'}:{row['rowid']}"),
             ("⏭ Пропустить", f"{t}:skip:{row['rowid']}")],
            [("➡️ Позже", f"{t}:later:{row['rowid']}")]]
    return text, btns + undo_row


def todo_later(conn: sqlite3.Connection, clock: Clock, rowid: int) -> None:
    """«Позже»: move the job to the end of the queue for today (it stays shortlisted)."""
    row = conn.execute("SELECT id, data_json FROM jobs WHERE rowid = ?", (rowid,)).fetchone()
    if row is None:
        return
    from ..clock import iso

    data = json.loads(row["data_json"] or "{}")
    data["later_at"] = iso(clock.now())             # sorts after every job not put off
    conn.execute("UPDATE jobs SET data_json = ? WHERE rowid = ?", (json.dumps(data, ensure_ascii=False), rowid))
    record_event(conn, clock, entity="job", entity_id=row["id"], kind="later", actor="owner")


def todo_restart(conn: sqlite3.Connection, protected: bool) -> None:
    """Forget every «Позже» of this queue: it starts again from the highest score. /protected does this each time it
    is called; without it the jobs put off stayed behind lower-scored ones, in the order they were tapped."""
    conn.execute("UPDATE jobs SET data_json = json_remove(data_json, '$.later_at') WHERE state = 'shortlisted' "
                 "AND protected = ? AND json_extract(data_json, '$.later_at') IS NOT NULL", (int(protected),))


def undo_job_action(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, action: str, rowid: int) -> str:
    """«Вернуть»: take back the last tap while nothing has gone out yet."""
    row = conn.execute("SELECT rowid, * FROM jobs WHERE rowid = ?", (rowid,)).fetchone()
    if row is None:
        return "Вакансия не найдена."
    title = f"{row['company']} — {row['title']}"
    if action == "skip":
        if row["state"] != "skipped":
            return f"{title}: уже {row['state']}."
        transition(conn, clock, "job", row["id"], "shortlisted", expected="skipped", actor="owner")
        return f"↩️ {title}: снова ждёт решения."
    if action in ("go", "draft"):
        app = conn.execute("SELECT id, state FROM applications WHERE job_id = ? AND state != 'withdrawn' "
                           "ORDER BY created_at DESC LIMIT 1", (row["id"],)).fetchone()
        if app is None:
            return f"{title}: заявки нет."
        if app["state"] not in ("draft", "tailoring", "ready"):
            return f"{title}: заявка уже у воркера ({app['state']}), вернуть нельзя."
        transition(conn, clock, "application", app["id"], "withdrawn", expected=app["state"], actor="owner")
        return f"↩️ {title}: заявка отозвана, вакансия снова ждёт решения."
    if action == "prot":
        prot.unprotect(Path(cfg.paths.config_dir) / "protected.yaml", conn, clock, row["company"])
        return f"↩️ {row['company']}: убрана из protected."
    if action == "later":
        data = json.loads(row["data_json"] or "{}")
        if data.pop("later_at", None):
            conn.execute("UPDATE jobs SET data_json = ? WHERE rowid = ?",
                         (json.dumps(data, ensure_ascii=False), rowid))
        return f"↩️ {title}: снова первая в очереди."
    return "Нечего возвращать."


def label_summary(conn: sqlite3.Connection, cfg: AppConfig, shortlisted_ids: list[str]) -> tuple[str, Buttons] | None:
    """One message after a labeling run instead of a card per job."""
    if not shortlisted_ids:
        return None
    waiting = todo_rows(conn, cfg)
    new_ids = set(shortlisted_ids)
    new_waiting = sum(1 for r in waiting if r["id"] in new_ids)
    auto = len(new_ids) - new_waiting
    text = (f"🔎 Новых в шортлисте: {len(new_ids)}\n"
            f"• берёт в работу сам (≥{cfg.policy.auto_approve_min_score}): {auto}\n"
            f"• ждут твоего решения: {new_waiting} (всего в очереди {len(waiting)})"
            if cfg.policy.auto_approve_min_score is not None else
            f"🔎 Новых в шортлисте: {len(new_ids)} · в очереди решений {len(waiting)}")
    return text, ([[(f"🗂 Разобрать ({len(waiting)})", "t:next:0")]] if waiting else [])


def auto_approve(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, create: bool = True) -> tuple[int, int]:
    """policy.auto_approve_min_score: take high-scoring shortlisted jobs into work and approve their
    CVs as the owner's tap would. Never a protected company; only platforms jobpipe applies on.
    Returns (applications created, ready applications approved)."""
    from .apply import platform_of

    threshold = cfg.policy.auto_approve_min_score
    if threshold is None:
        return 0, 0
    score = "CAST(json_extract(j.data_json, '$.label.score') AS INTEGER)"
    created = 0
    rows = conn.execute(
        f"SELECT j.rowid, j.* FROM jobs j WHERE j.state = 'shortlisted' AND j.protected = 0 AND {score} >= ? "
        "AND j.id NOT IN (SELECT job_id FROM applications) "
        f"ORDER BY {score} DESC", (threshold,)).fetchall()
    busy = {(c or "").strip().lower() for (c,) in conn.execute(
        "SELECT DISTINCT j.company FROM applications a JOIN jobs j ON j.id = a.job_id "
        "WHERE a.state NOT IN ('withdrawn', 'rejected')")} if create and rows else set()
    for row in rows if create else []:
        if created >= cfg.policy.auto_approve_per_run:
            break
        if platform_of(row["url"], row["source"]) not in cfg.policy.apply_platforms:
            continue
        # One automatic application per company at a time (best-scoring job first): five
        # applications to one employer on one day look like spam. The owner can still tap more.
        # Compared here: SQLite's lower() leaves Cyrillic alone.
        name = (row["company"] or "").strip().lower()
        if name in busy:
            continue
        if not handle_job_action(conn, clock, cfg, "go", row["rowid"]).startswith("✅"):
            continue
        busy.add(name)
        app_id = f"app:{row['id']}"
        data = app_data.load(conn, app_id)
        data.auto_approved = True
        app_data.save(conn, app_id, data)
        record_event(conn, clock, entity="application", entity_id=app_id, kind="auto_selected", actor="policy",
                     data={"score": json.loads(row["data_json"] or "{}").get("label", {}).get("score"),
                           "threshold": threshold})
        created += 1
    approved = 0
    for app in conn.execute(
            f"SELECT a.id, a.data_json FROM applications a JOIN jobs j ON j.id = a.job_id WHERE a.state = 'ready' "
            f"AND j.protected = 0 AND {score} >= ?", (threshold,)).fetchall():
        data = ApplicationData.from_json(app["data_json"])
        if data.approved_cv or data.manual or data.blocked:
            continue
        data.approved_cv = True
        data.auto_approved = True
        app_data.save(conn, app["id"], data)
        record_event(conn, clock, entity="application", entity_id=app["id"], kind="approved", actor="policy",
                     data={"what": "cv_letter", "threshold": threshold})
        approved += 1
    return created, approved


# --- rating labels (S2 done-condition: owner agrees with >= 80% of 30 random labels) ----------

RATING_SAMPLE = 30


def next_rating_card(conn: sqlite3.Connection, rng: random.Random | None = None) -> tuple[str, Buttons] | None:
    rated = {r[0] for r in conn.execute("SELECT entity_id FROM events WHERE entity = 'job' AND kind = 'rated'")}
    if len(rated) >= RATING_SAMPLE:
        return None            # the S2 check is a sample of 30: more votes would shift the percentage
    rows = [r for r in conn.execute(
        "SELECT rowid, * FROM jobs WHERE state IN ('labeled', 'shortlisted', 'skipped') "
        "AND json_extract(data_json, '$.label') IS NOT NULL").fetchall() if r["id"] not in rated]
    if not rows:
        return None
    row = (rng or random.Random()).choice(rows)
    label = json.loads(row["data_json"])["label"]
    done = len(rated)
    text = f"Оценка разметки {done + 1}/30. Согласен с решением «{row['state']}»?\n\n" + card_text(row, label)
    return text, [[("👍 Согласен", f"r:up:{row['rowid']}"), ("👎 Нет", f"r:down:{row['rowid']}")]]


def record_rating(conn: sqlite3.Connection, clock: Clock, rowid: int, vote: str) -> str:
    row = conn.execute("SELECT id FROM jobs WHERE rowid = ?", (rowid,)).fetchone()
    if row is None:
        return "Вакансия не найдена."
    record_event(conn, clock, entity="job", entity_id=row["id"], kind="rated", actor="owner",
                 data={"vote": vote})
    up, total = agreement(conn)
    return f"Записал. Согласие: {up}/{total} ({round(100 * up / total)}%)."


def agreement(conn: sqlite3.Connection) -> tuple[int, int]:
    rows = conn.execute("SELECT data_json FROM events WHERE entity = 'job' AND kind = 'rated'").fetchall()
    votes = [json.loads(r[0]).get("vote") for r in rows]
    return votes.count("up"), len(votes)


# --- application approval cards (S3) --------------------------------------------------------


def application_card_text(conn: sqlite3.Connection, app_id: str) -> tuple[str, dict]:
    app = conn.execute("SELECT * FROM applications WHERE id = ?", (app_id,)).fetchone()
    job = conn.execute("SELECT * FROM jobs WHERE id = ?", (app["job_id"],)).fetchone()
    data = ApplicationData.from_json(app["data_json"])
    arts = data.artifacts
    plan = {}
    if arts.get("plan") and Path(arts["plan"]).exists():
        plan = json.loads(Path(arts["plan"]).read_text(encoding="utf-8"))
    letter = ""
    if arts.get("letter"):
        path = Path(arts["letter"])
        letter = path.read_text(encoding="utf-8") if path.is_file() else f"(файла письма нет: {path.name})"
    lines = [("🛡 " if job["protected"] else "") + f"Заявка: {job['company']} — {job['title']}", job["url"] or "", ""]
    if plan.get("summary"):
        lines += [f"Summary: {plan['summary']}", ""]
    diff = plan.get("diff") or []
    if diff:
        lines.append("Отличия от канонического CV:")
        lines += [f"  {d[:150]}" for d in diff[:12]]
        if len(diff) > 12:
            lines.append(f"  …ещё {len(diff) - 12}")
        lines.append("")
    gaps = (plan.get("plan") or {}).get("gaps") or []
    if gaps:
        lines.append("Пробелы: " + "; ".join(gaps[:5]))
    if letter:
        lines += ["", "Письмо:", letter]
    for n in data.notes[:5]:
        lines.append(f"ℹ️ {n}")
    return "\n".join(lines), arts


def send_application_card(conn: sqlite3.Connection, notifier: Notifier, app_id: str) -> bool:
    text, arts = application_card_text(conn, app_id)
    rowid = conn.execute("SELECT rowid FROM applications WHERE id = ?", (app_id,)).fetchone()[0]
    send_file = getattr(notifier, "send_file", None)
    cv = arts.get("pdf") or arts.get("tex")
    if cv and send_file:
        send_file(cv, caption="CV " + ("(PDF)" if arts.get("pdf") else "(LaTeX: tectonic не установлен)"))
    return notifier.send(text, buttons=[[("✅ Одобрить", f"a:ok:{rowid}"), ("🔁 Переделать", f"a:redo:{rowid}")],
                                        [("🗑 Отменить", f"a:cancel:{rowid}")]])


def handle_app_action(conn: sqlite3.Connection, clock: Clock, action: str, rowid: int) -> str:
    app = conn.execute("SELECT rowid, * FROM applications WHERE rowid = ?", (rowid,)).fetchone()
    if app is None:
        return "Заявка не найдена."
    data = ApplicationData.from_json(app["data_json"])
    if action == "ok":
        if app["state"] != "ready":
            return f"Заявка в состоянии {app['state']}: одобрять нечего."
        data.approved_cv = True
        app_data.save(conn, app["id"], data)
        record_event(conn, clock, entity="application", entity_id=app["id"], kind="approved", actor="owner",
                     data={"what": "cv_letter"})
        return "✅ CV и письмо одобрены. Подача — S4 (по политике автономии)."
    if action == "redo":
        data.clear("approved_cv")
        data.blocked = []
        app_data.save(conn, app["id"], data)
        if app["state"] == "ready":
            transition(conn, clock, "application", app["id"], "tailoring", expected="ready", actor="owner")
            transition(conn, clock, "application", app["id"], "draft", expected="tailoring", actor="owner")
        elif app["state"] != "draft":
            return f"Заявка в состоянии {app['state']}: переделать нельзя."
        return "🔁 Переделаю при следующем запуске тейлоринга (раз в час) или командой `jobpipe run tailor`."
    if action == "cancel":
        if app["state"] in ("withdrawn", "rejected", "offer"):
            return f"Заявка уже {app['state']}."
        transition(conn, clock, "application", app["id"], "withdrawn", actor="owner")
        return "🗑 Заявка отменена."
    return "Неизвестное действие."
