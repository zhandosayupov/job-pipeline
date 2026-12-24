"""Form questions the knowledge base could not answer (ADR 0030).

A required question with no answer in kb/answers.yaml becomes one row here and one Telegram card,
however many applications ask it. The owner answers once: with a button for a list question, or with
a text message. The answer is the owner's own words, so it is used verbatim, without the truth gate.
It is appended to kb/answers.yaml under a pattern made from the question, with the company name
replaced by `.+` so "Have you interviewed at Anthropic before?" also covers the next company. Every
application that waited on it is sent back to be filled again.

Not asked here: salary (policy.yaml sends it to the owner per application) and optional fields.
"""
from __future__ import annotations

import json
import re
import shutil
import sqlite3
from pathlib import Path

import yaml

from ..clock import Clock, iso
from ..config.settings import AppConfig
from ..ports.notifier import Buttons
from . import app_data, control
from .app_data import ApplicationData
from .events import transition

TEXT_FLAG = "questions.awaiting_text"
NOT_ASKED_TOPICS = {"compensation"}
# Work the owner has to do, not a fact to state: a take-home exercise, a test task, a code sample.
# A piece of work the owner must do (a take-home, an exercise to submit), not a question. "Assignment" alone
# is not one: "inventory, assignment, refresh, disposal" of devices was taken for a test task (2026-12-06).
WORK_ITEM = re.compile(r"exercise|take[- ]?home|(?:coding|technical|home) (?:assignment|challenge|test)|"
                       r"(?:complete|submit)\w* (?:the|this|an?|your) assignment|test task|code sample|"
                       r"тестов\w* задани", re.I)
# The LLM saying it does not know: never saved as the owner's answer.
NO_FACT = re.compile(r"provided facts|the facts (?:do not|don't)|"
                     r"(?:cannot|can't|unable to) (?:provide|answer|determine)|"
                     r"\b(?:is|are) not (?:mentioned|specified|stated|provided)\b|"
                     r"no information (?:about|on|regarding)|not (?:mentioned|specified|stated) in the", re.I)
MAX_BUTTONS = 12            # a choice list up to this long is answered by its buttons (9-item lists looped)


def pattern_for(label: str, company: str | None = None) -> str:
    """A regex for this question: whitespace-tolerant, the company name generalised."""
    text = " ".join(label.replace("*", " ").split()).strip().lower()
    rx = re.escape(text).replace(r"\ ", r"\s+")
    from .derive import _WORKED_AT

    if company and not _WORKED_AT.search(text):     # "worked at Snowflake?" is about Snowflake only
        name = re.escape(" ".join(company.split()).lower()).replace(r"\ ", r"\s+")
        if name and name in rx:
            rx = rx.replace(name, ".+")
    return "^" + rx + "$"


def record(conn: sqlite3.Connection, clock: Clock, app_id: str, company: str | None,
           unanswered: list[dict]) -> list[int]:
    """Store the required unanswered questions of one application. Returns ids of new questions."""
    new = []
    for f in unanswered:
        if not f.get("required") or f.get("kind") == "file":
            continue                     # files are the CV/letter, never a question for the owner
        if WORK_ITEM.search(f.get("label", "")):
            continue                     # reported with the application: «нужно тестовое задание»
        from .forms import topic_of

        if topic_of(f["label"]) in NOT_ASKED_TOPICS:
            continue
        pat = pattern_for(f["label"], company)
        row = conn.execute("SELECT id, app_ids_json, state FROM questions WHERE pattern = ?", (pat,)).fetchone()
        if row is None:
            cur = conn.execute(
                "INSERT INTO questions(pattern, label, kind, options_json, app_ids_json, created_at) "
                "VALUES (?, ?, ?, ?, ?, ?)",
                (pat, " ".join(f["label"].split()), f.get("kind") or "text",
                 json.dumps(f.get("options") or [], ensure_ascii=False), json.dumps([app_id]), iso(clock.now())))
            new.append(cur.lastrowid)
            continue
        apps = json.loads(row["app_ids_json"] or "[]")
        if row["state"] == "skipped":
            # Skipped, yet a form still needs it to be sent: back to the owner, or the application waits
            # for an answer nobody is asked for (Stripe's US-city question, 2026-12-07).
            conn.execute("UPDATE questions SET state = 'open' WHERE id = ?", (row["id"],))
            new.append(row["id"])
        if row["state"] == "answered":
            # Answered, yet the form still has it unanswered: the saved answer fits none of this form's
            # options ("Parsed from web" vs a list of sources, 2026-12-06). Asked again with these options:
            # the LLM batch first, then the owner. The new answer wins over the old (kb.answer_for).
            conn.execute("UPDATE questions SET state = 'open', kind = ?, options_json = ?, llm_fails = 0, "
                         "auto_tried_at = NULL, llm_queued_at = NULL WHERE id = ?",
                         (f.get("kind") or "text", json.dumps(f.get("options") or [], ensure_ascii=False), row["id"]))
            new.append(row["id"])
        if app_id not in apps:
            apps.append(app_id)
            conn.execute("UPDATE questions SET app_ids_json = ? WHERE id = ?", (json.dumps(apps), row["id"]))
    return new


NUDGE_FLAG, NUDGE_HOURS = "questions.nudged_at", 2


def nudge_due(conn: sqlite3.Connection, clock: Clock) -> bool:
    """New questions while others still wait: remind with the queue at most every 2 hours."""
    from datetime import timedelta

    last = control.get_flag(conn, NUDGE_FLAG) or ""
    if last and last > iso(clock.now() - timedelta(hours=NUDGE_HOURS)):
        return False
    control.set_flag(conn, clock, NUDGE_FLAG, iso(clock.now()), actor="questions")
    return True


def open_ids(conn: sqlite3.Connection, clock: Clock | None = None) -> list[int]:
    """Open questions in queue order. With a clock, one the LLM works on in the background is left out
    (it comes back after 10 minutes if the LLM hangs)."""
    from datetime import timedelta

    cutoff = iso(clock.now() - timedelta(minutes=10)) if clock else "9999"
    return [r[0] for r in conn.execute(
        "SELECT id FROM questions WHERE state = 'open' AND (llm_queued_at IS NULL OR llm_queued_at < ?) "
        "ORDER BY created_at, id", (cutoff,))]


def sweep(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, kb) -> int:
    """Close open questions the knowledge base can answer now (a profile field, an answer saved since):
    the owner is never asked twice. Their applications are filled again."""
    from .forms import FormField, resolve

    closed = 0
    for row in conn.execute("SELECT * FROM questions WHERE state = 'open'").fetchall():
        f = FormField(key="#q", label=row["label"], kind=row["kind"] if row["kind"] in (
            "text", "textarea", "select", "radio", "checkbox", "checkboxes", "combobox", "buttons",
            "number", "date") else "text",      # a date as text closed the question with words the form refused
            required=True, options=json.loads(row["options_json"] or "[]"))
        res = resolve([f], kb, cfg.policy, job_country=None)
        if res.answers:
            conn.execute("UPDATE questions SET state = 'answered', answer = ?, answered_at = ? WHERE id = ?",
                         (res.answers[0].value, iso(clock.now()), row["id"]))
            refill(conn, clock, json.loads(row["app_ids_json"] or "[]"))
            closed += 1
    return closed


def next_card(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, note: str = "") -> tuple[str, Buttons]:
    """The first open question as one message the owner answers in place; after an answer the same
    message becomes the next question."""
    # No sweep here: it loaded the KB and resolved every open question on each tap (slow with 140 open).
    # The apply run sweeps before its batch pass (apply.answer_questions).
    ids = open_ids(conn, clock)
    head = (note + "\n\n") if note else ""
    if not ids:
        return head + "✅ Вопросов нет: на всё, что спрашивали формы, ответ есть.", []
    q = conn.execute("SELECT * FROM questions WHERE id = ?", (ids[0],)).fetchone()
    options = json.loads(q["options_json"] or "[]")
    waiting = len(json.loads(q["app_ids_json"] or "[]"))
    text = (f"{head}❓ Вопрос 1 из {len(ids)} — отвечаешь один раз, дальше подставлю сам\n\n{q['label']}\n\n"
            f"Ждут ответа заявок: {waiting}")
    buttons: Buttons = []
    if options and q["kind"] == "checkboxes" and len(options) <= MAX_MULTI:
        # Several answers (the owner, 2026-12-07): each tap toggles one, «Готово» saves them all.
        chosen = set(selection(conn, q["id"]))
        cells = [(("✅ " if i in chosen else "⬜ ") + o[:28], f"q:m:{q['id']}:{i}") for i, o in enumerate(options)]
        buttons += [cells[i:i + 2] for i in range(0, len(cells), 2)]
        buttons.append([(f"💾 Готово ({len(chosen)})", f"q:md:{q['id']}")])
        text += "\n\nМожно выбрать несколько: отметь и нажми «Готово»."
    elif options and len(options) <= MAX_BUTTONS:
        buttons += [[(o[:60], f"q:a:{q['id']}:{i}")] for i, o in enumerate(options)]
    if q["kind"] in ("text", "textarea") and (q["llm_fails"] or 0) < cfg.policy.question_llm_max_fails:
        buttons.append([("🤖 Пусть ответит LLM (из базы знаний)", f"q:l:{q['id']}")])
    buttons.append([("✍️ Текстом", f"q:t:{q['id']}"), ("➡️ Позже", f"q:n:{q['id']}"),
                    ("🚫 Не отвечать", f"q:x:{q['id']}")])
    return text, buttons


MAX_MULTI = 40                 # checkbox lists up to this long are ticked with buttons


def selection(conn: sqlite3.Connection, qid: int) -> list[int]:
    from . import control

    raw = control.get_flag(conn, f"question.sel.{qid}") or ""
    return [int(x) for x in raw.split(",") if x.strip().isdigit()]


def toggle(conn: sqlite3.Connection, clock: Clock, qid: int, idx: int) -> None:
    from . import control

    sel = selection(conn, qid)
    sel = [x for x in sel if x != idx] if idx in sel else [*sel, idx]
    control.set_flag(conn, clock, f"question.sel.{qid}", ",".join(map(str, sorted(sel))), actor="owner")


def answer_selection(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, qid: int) -> str:
    from . import control

    row = conn.execute("SELECT options_json FROM questions WHERE id = ?", (qid,)).fetchone()
    options = json.loads(row["options_json"] or "[]") if row else []
    picked = [options[i] for i in selection(conn, qid) if 0 <= i < len(options)]
    if not picked:
        return "Ничего не отмечено."
    control.set_flag(conn, clock, f"question.sel.{qid}", "", actor="owner")
    return answer(conn, clock, cfg, qid, "; ".join(picked))


def later(conn: sqlite3.Connection, clock: Clock, qid: int) -> None:
    conn.execute("UPDATE questions SET created_at = ? WHERE id = ?", (iso(clock.now()), qid))


def _kb_answers_path(cfg: AppConfig) -> Path:
    return Path(cfg.paths.home) / "kb" / "answers.yaml"


def save_answer(cfg: AppConfig, pattern: str, label: str, answer: str) -> None:
    """Append to kb/answers.yaml, keeping the owner's comments; restore the file if it no longer loads."""
    from . import kb as kbmod

    path = _kb_answers_path(cfg)
    backup = path.with_suffix(".yaml.bak")
    if path.exists():
        shutil.copy2(path, backup)
        text = path.read_text(encoding="utf-8")
    else:
        text = "answers:\n"
    if not re.search(r"^answers:", text, re.M):
        text += "\nanswers:\n"
    item = yaml.safe_dump([{"topic": "form", "question_patterns": [pattern], "answer": answer}],
                          allow_unicode=True, width=1000, sort_keys=False)
    item += f"  # asked as: {label[:150]}\n"
    block = "".join("  " + ln + "\n" for ln in item.splitlines())
    path.write_text(text.rstrip("\n") + "\n" + block, encoding="utf-8")
    try:
        kbmod.load(path.parent)
    except Exception:
        if backup.exists():
            shutil.copy2(backup, path)
        raise


def answer(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, qid: int, value: str,
           by_owner: bool = True) -> str:
    q = conn.execute("SELECT * FROM questions WHERE id = ?", (qid,)).fetchone()
    if q is None:
        return "Вопрос не найден."
    if q["state"] == "answered":
        return f"Уже отвечено: {q['answer']}"
    value = value.strip()
    if not value:
        return "Пустой ответ не сохраняю."
    if not by_owner and NO_FACT.search(value):
        # The LLM saying it does not know ("The provided facts do not mention the company name...") is not
        # an answer: it was saved and typed into forms (2026-12-07). The question goes to the owner.
        conn.execute("UPDATE questions SET llm_fails = llm_fails + 1, auto_tried_at = ? WHERE id = ?",
                     (iso(clock.now()), qid))
        return "LLM не знает ответа: вопрос остаётся тебе."
    if q["kind"] == "number" and not re.search(r"\d", value):
        return "В это поле нужно число цифрами."
    if q["kind"] == "date":
        # "Tomorrow" was saved, refused by the date field and asked again, 15 fills in five hours (2026-12-24)
        from .forms import start_date_from

        if start_date_from(value) is None:
            return "Не понял дату. Напиши, например: завтра, через 2 недели или 25.01.2027 (не в прошлом)."
    options = json.loads(q["options_json"] or "[]")
    if options and q["kind"] in ("select", "radio", "combobox", "buttons", "checkboxes"):
        # A typed answer that fits none of the form's options would be asked again and again ("Good" for
        # a list of "Top 20% at school"..., 2026-12-07): it is matched to an option or refused here.
        from .forms import _pick_option

        parts = [x.strip() for x in value.split(";") if x.strip()] if q["kind"] == "checkboxes" else [value]
        picked = [_pick_option(options, x) for x in parts]
        if any(x is None for x in picked):
            return "Такого варианта в форме нет. Выбери из: " + "; ".join(options)[:900]
        value = "; ".join(picked)
        if not value:                 # only separators: nothing was chosen
            return "Пустой ответ не сохраняю."
    save_answer(cfg, q["pattern"], q["label"], value)
    conn.execute("UPDATE questions SET state = 'answered', answer = ?, answered_at = ? WHERE id = ?",
                 (value, iso(clock.now()), qid))
    if by_owner:                      # the batch pass must not cancel an answer the owner is typing
        control.set_flag(conn, clock, TEXT_FLAG, "", actor="owner")
    refilled = refill(conn, clock, json.loads(q["app_ids_json"] or "[]"))
    return f"✅ Запомнил: «{value[:80]}». Заявок отправлено на перезаполнение: {refilled}."


def llm_answer(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, qid: int, router, kb,
               raise_unavailable: bool = False) -> str:
    """«🤖 LLM»: an answer written from the KB facts only, checked by the truth gate; saved like the
    owner's own answer when every claim is backed, otherwise the question stays open."""
    from pydantic import BaseModel

    from .llm_router import LLMUnavailable
    from .truth import TruthGate

    class FormAnswer(BaseModel):
        answer: str

    q = conn.execute("SELECT * FROM questions WHERE id = ?", (qid,)).fetchone()
    if q is None:
        return "Вопрос не найден."
    apps = json.loads(q["app_ids_json"] or "[]")
    company = ""
    if apps:
        row = conn.execute("SELECT j.company FROM jobs j JOIN applications a ON a.job_id = j.id WHERE a.id = ?",
                           (apps[0],)).fetchone()
        company = row["company"] if row else ""
    facts = [{"wordings": f.wordings(), "tech": f.tech} for f in kb.facts]
    try:
        out = router.complete("form_answer", {"question": q["label"], "company": company, "language": "English",
                                              "facts": json.dumps(facts, ensure_ascii=False)},
                              schema=FormAnswer, personal=True)
    except LLMUnavailable as e:
        if raise_unavailable:
            raise                        # the queue retries it later, with backoff
        return f"LLM сейчас недоступен ({str(e)[:80]}). Ответь текстом или нажми позже."
    text = " ".join(out.data.answer.split())
    if len(text.split()) < MIN_ANSWER_WORDS:
        return f"LLM дал ответ «{text[:60]}», проверить его по базе знаний нечем — не сохраняю. Ответь сам."
    rep = TruthGate(kb, allowed_extra=[company]).check(text)
    if not rep.ok:
        bad = ", ".join(c.text for c in rep.unmatched)[:200]
        return f"LLM написал то, чего нет в базе знаний ({bad}) — не сохраняю. Ответь текстом."
    # by_owner=False: a background answer must not cancel the text the owner is typing for another question
    return answer(conn, clock, cfg, qid, text, by_owner=False)


def skip(conn: sqlite3.Connection, clock: Clock, qid: int) -> str:
    conn.execute("UPDATE questions SET state = 'skipped' WHERE id = ?", (qid,))
    control.set_flag(conn, clock, TEXT_FLAG, "", actor="owner")
    return "Ок, на этот вопрос не отвечаю: такие заявки останутся у тебя на решение."


def ask_text(conn: sqlite3.Connection, clock: Clock, qid: int) -> str:
    q = conn.execute("SELECT label FROM questions WHERE id = ?", (qid,)).fetchone()
    if q is None:
        return "Вопрос не найден."
    control.set_flag(conn, clock, TEXT_FLAG, str(qid), actor="owner")
    return f"Напиши ответ следующим сообщением (или «отмена»):\n\n{q['label']}"


def awaiting_text(conn: sqlite3.Connection) -> int | None:
    v = control.get_flag(conn, TEXT_FLAG)
    return int(v) if v and v.isdigit() else None


def refill(conn: sqlite3.Connection, clock: Clock, app_ids: list[str]) -> int:
    """Applications parked with a dry-run report or for the owner go back to `ready`: the next apply
    run fills them again, now with the answer."""
    n = 0
    for app_id in app_ids:
        row = conn.execute("SELECT state, data_json FROM applications WHERE id = ?", (app_id,)).fetchone()
        if row is None or row["state"] not in ("awaiting_approval",):
            continue
        data = ApplicationData.from_json(row["data_json"])
        data.clear("dry_run_done", "form", "decision")
        app_data.save(conn, app_id, data)
        transition(conn, clock, "application", app_id, "ready", expected="awaiting_approval", actor="owner",
                   data={"refill": "question answered"})
        n += 1
    return n


# --- the batch pass (ADR 0032): the LLM first, the owner only for what it cannot answer ------------

AUTO_BATCH = 10
SAVED_PER_BATCH = 25       # the saved answers closest to the batch's questions: the prompt fits Groq's 8K TPM
FACTS_PER_BATCH = 15       # the facts closest to the batch's questions (same word-overlap search)
_WORD = re.compile(r"[\w+#]{3,}")


def _closest_saved(saved: list[tuple[str, str, str]], labels: list[str], k: int = SAVED_PER_BATCH) -> list[int]:
    """Indexes of the saved answers sharing the most words with any question of the batch."""
    words = [set(_WORD.findall(lb.lower())) for lb in labels]
    def score(i: int) -> int:
        mine = set(_WORD.findall((saved[i][0] + " " + saved[i][1]).lower()))
        return max((len(mine & w) for w in words), default=0)
    ranked = sorted(range(len(saved)), key=lambda i: (-score(i), i))
    return sorted(ranked[:k])
_CHOICE_KINDS = ("select", "radio", "checkbox", "checkboxes", "combobox", "buttons")


def _readable(pattern: str) -> str:
    """A saved answer's regex as the question it came from: `^have\\s+you...$` -> `have you ...`."""
    s = pattern.strip("^$").replace(r"\s+", " ").replace(".+", "<company>")
    return re.sub(r"\\(.)", r"\1", s)


def _saved_answers(kb) -> list[tuple[str, str, str]]:
    """(topic, question, answer) for every saved answer, numbered by list position."""
    return [(a.topic, " | ".join(_readable(p) for p in a.question_patterns[:3]), a.answer) for a in kb.answers]


def _choice(kind: str, options: list[str], value: str) -> str | None:
    from .forms import _pick_many, _pick_option

    if kind not in _CHOICE_KINDS or not options:
        return value
    if kind == "checkboxes":
        return _pick_many(options, value)
    hit = _pick_option(options, value)
    return hit if hit in options else None


# Saved answers on these topics hold no claim about experience: the owner's own words for them may answer
# a rephrased question typed into a text field.
_OWN_WORDS_TOPICS = ("notice_period", "start_date", "relocation", "reason_for_leaving", "references")
_FILLER = frozenset("""a an the and or of to in on at for with from by as is are be been was were do does did have
has had will would can could should you your we our us i my me it its this that these those any please if
not""".split())  # noqa: SIM905 - a list of words reads better as text
MIN_ANSWER_WORDS = 4     # «Yes», «3 years»: nothing in them can be checked against the facts


def _words(text: str) -> set[str]:
    return {w.rstrip("s") for w in re.findall(r"[\w+#]+", text.casefold()) if w not in _FILLER}


def _same_question(label: str, asked: str, company: str) -> bool:
    """The new question asks what the saved one asked: nearly all of its words, and every name it mentions.
    The LLM's own matching took «years as a Solutions Engineer» for general experience and on-site days in
    Sunnyvale for a London office."""
    mine = _words(label) - _words(company)
    names = {w.casefold().rstrip("s") for w in re.findall(r"(?<!^)(?<![.?!] )\b[A-Z][\w+#]*", label.strip())}
    names -= _FILLER | _words(company)
    return any(mine and len(mine & theirs) >= 0.8 * len(mine) and names <= theirs
               for theirs in map(_words, asked.split(" | ")))


def _accept(q: sqlite3.Row, item, saved: list[tuple[str, str, str]], kb, company: str) -> tuple[str, str] | None:
    """The answer to save and where it came from, or None: the owner is asked. The LLM never picks an option
    on its own, because nothing can check a «Yes» against the facts (ADR 0044). It may repeat the owner's
    saved answer to the same question, or write text that cites facts and passes the truth gate."""
    from .forms import topic_of
    from .truth import TruthGate

    options = json.loads(q["options_json"] or "[]")
    topic = topic_of(q["label"])
    choice = q["kind"] in _CHOICE_KINDS and bool(options)
    if item.source == "saved" and item.saved is not None and 0 <= item.saved < len(saved):
        saved_topic, asked, answer_text = saved[item.saved]
        if topic in ("visa", "citizenship"):
            return None          # derived by rule from the job's country (ADR 0016), never matched by an LLM
        own_words = (saved_topic in _OWN_WORDS_TOPICS
                     and (topic == saved_topic or (topic is None and not choice and q["kind"] != "number")))
        if not own_words and not _same_question(q["label"], asked, company):
            return None
        value = _choice(q["kind"], options, answer_text)
        return (value, "saved") if value else None
    if item.source != "facts" or topic is not None or choice or q["kind"] == "number" or not item.answer:
        return None
    ids = {f.id for f in kb.facts}
    evidence = [e for e in item.evidence if e in ids]
    if not evidence:
        return None                      # no fact named: a guess, not an answer
    value = " ".join(item.answer.split())
    if len(value.split()) < MIN_ANSWER_WORDS:
        return None
    if not TruthGate(kb, allowed_extra=[company] if company else None).check(value).ok:
        return None
    return value, "facts"


def auto_answer(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, router, kb,
                limit: int = AUTO_BATCH * 2) -> dict:
    """Open questions the batch pass has not tried yet, AUTO_BATCH per LLM call: each is matched to a saved
    answer of the owner's (same question, other words) or answered from the KB facts. What passes is saved
    to kb/answers.yaml like the owner's own answer and its applications are filled again; the rest is marked
    tried and waits for the owner. A failed call leaves the questions untried for the next run."""
    from pydantic import BaseModel, Field

    from .llm_router import LLMUnavailable

    class Item(BaseModel):
        id: int
        source: str = "unknown"
        saved: int | None = None
        answer: str | None = None
        evidence: list[str] = Field(default_factory=list)

    class Batch(BaseModel):
        items: list[Item] = Field(default_factory=list)

    out = {"tried": 0, "answered": 0, "for_owner": 0, "error": None, "by_rule": 0}
    out["by_rule"] = _by_rule(conn, clock, cfg, kb)
    out["answered"] += out["by_rule"]
    rows = conn.execute("SELECT * FROM questions WHERE state = 'open' AND auto_tried_at IS NULL "
                        "ORDER BY created_at, id LIMIT ?", (limit,)).fetchall()
    if not rows:
        return out
    saved = _saved_answers(kb)
    # facts searched the same way as saved answers: by words shared with the batch's questions
    fact_docs = [("", " ".join([f.statement, *f.tech, *f.tags]), "") for f in kb.facts]
    for start in range(0, len(rows), AUTO_BATCH):
        chunk = rows[start:start + AUTO_BATCH]
        labels = [r["label"] for r in chunk]
        near = _closest_saved(saved, labels)
        facts_txt = "\n".join(f"{kb.facts[i].id}: {kb.facts[i].statement}"
                              for i in _closest_saved(fact_docs, labels, k=FACTS_PER_BATCH)) or "(none)"
        saved_txt = "\n".join(f"{i}: [{saved[i][0]}] {saved[i][1][:120]} -> {saved[i][2][:150]}"
                              for i in near) or "(none)"
        qs = [{"id": r["id"], "question": r["label"], "kind": r["kind"],
               **({"options": json.loads(r["options_json"])} if json.loads(r["options_json"] or "[]") else {})}
              for r in chunk]
        try:
            res = router.complete("form_answer_batch", {"saved": saved_txt, "facts": facts_txt,
                                                        "questions": json.dumps(qs, ensure_ascii=False)},
                                  schema=Batch, personal=True)
        except LLMUnavailable as e:
            out["error"] = str(e)[:200]
            break
        items = {it.id: it for it in res.data.items}
        for r in chunk:
            out["tried"] += 1
            company = _company_of(conn, r)
            got = _accept(r, items[r["id"]], saved, kb, company) if r["id"] in items else None
            if got:
                answer(conn, clock, cfg, r["id"], got[0], by_owner=False)
                out["answered"] += 1
            else:
                out["for_owner"] += 1
            conn.execute("UPDATE questions SET auto_tried_at = ? WHERE id = ?", (iso(clock.now()), r["id"]))
    return out


def _company_of(conn: sqlite3.Connection, q: sqlite3.Row) -> str:
    apps = json.loads(q["app_ids_json"] or "[]")
    if not apps:
        return ""
    row = conn.execute("SELECT j.company FROM jobs j JOIN applications a ON a.job_id = j.id WHERE a.id = ?",
                       (apps[0],)).fetchone()
    return row["company"] if row else ""


def untried(conn: sqlite3.Connection) -> int:
    return conn.execute("SELECT COUNT(*) FROM questions WHERE state = 'open' AND auto_tried_at IS NULL").fetchone()[0]


def _by_rule(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, kb) -> int:
    """Open questions settled by rule (services.derive, ADR 0033), tried or not: no LLM call."""
    from .derive import derive

    n = 0
    for r in conn.execute("SELECT * FROM questions WHERE state = 'open' ORDER BY id").fetchall():
        company, source = _company_of(conn, r), _source_of(conn, r)
        value = derive(r["label"], r["kind"], json.loads(r["options_json"] or "[]"), kb, cfg.policy,
                       company=company, source=source)
        if value:
            answer(conn, clock, cfg, r["id"], value, by_owner=False)
            n += 1
    return n


def _source_of(conn: sqlite3.Connection, q: sqlite3.Row) -> str:
    apps = json.loads(q["app_ids_json"] or "[]")
    if not apps:
        return ""
    row = conn.execute("SELECT j.source FROM jobs j JOIN applications a ON a.job_id = j.id WHERE a.id = ?",
                       (apps[0],)).fetchone()
    return row["source"] if row else ""


def undo(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, qid: int) -> str:
    """«↩️ Отменить ответ»: the answer is taken out of kb/answers.yaml and the question asked again.
    Applications already sent with it are not taken back (that cannot be undone); those still waiting
    are filled again and come back to the owner with the question."""
    q = conn.execute("SELECT * FROM questions WHERE id = ?", (qid,)).fetchone()
    if q is None or q["state"] != "answered":
        return "Отменять нечего."
    removed = _remove_answer(cfg, q["pattern"])
    conn.execute("UPDATE questions SET state = 'open', answer = NULL, answered_at = NULL, auto_tried_at = ? "
                 "WHERE id = ?", (iso(clock.now()), qid))    # tried: the batch pass must not re-answer it
    conn.execute("UPDATE questions SET created_at = ? WHERE id = ?", ("0000", qid))   # first in the queue
    sent = conn.execute(
        "SELECT count(*) FROM applications WHERE state IN ('submitting','applied','submit_unknown','replied') "
        "AND id IN (SELECT value FROM json_each(?))", (q["app_ids_json"] or "[]",)).fetchone()[0]
    return (f"↩️ Ответ «{(q['answer'] or '')[:60]}» отменён" + ("" if removed else " (в answers.yaml его не было)")
            + ". Вопрос снова в очереди." + (f" Уже отправлено с ним заявок: {sent} — их не вернуть." if sent else ""))


def _remove_answer(cfg: AppConfig, pattern: str) -> bool:
    """Drop the answers.yaml item saved under `pattern`, keeping the rest of the file (and its comments)."""
    from . import kb as kbmod

    path = _kb_answers_path(cfg)
    if not path.exists():
        return False
    text = path.read_text(encoding="utf-8")
    parts = re.split(r"(?m)^(?=  - )", text)
    keep, removed = [], False
    for part in parts:
        if part.startswith("  - ") and not removed:
            try:
                item = (yaml.safe_load(part) or [{}])[0]
            except Exception:
                item = {}
            if isinstance(item, dict) and pattern in (item.get("question_patterns") or []):
                removed = True
                continue
        keep.append(part)
    if removed:
        shutil.copy2(path, path.with_suffix(".yaml.bak"))
        path.write_text("".join(keep), encoding="utf-8")
        kbmod.load(path.parent)              # still loads, or this raises before anything else changes
    return removed


def queue_llm(conn: sqlite3.Connection, clock: Clock, qid: int) -> str:
    """«🤖 LLM» tap: the question goes to the background LLM queue and to the end of the owner's queue;
    the message shows the next question at once."""
    conn.execute("UPDATE questions SET llm_queued_at = ?, created_at = ? WHERE id = ? AND state = 'open'",
                 (iso(clock.now()), iso(clock.now()), qid))
    return "🤖 Отдал LLM, отвечу в фоне. Не получится — вопрос тихо вернётся в очередь."


QUESTION_LLM = "question.llm"


def queue_llm_task(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, qid: int) -> None:
    """«🤖 LLM» tap: a task for the queue runner (VM timer, every minute). It survives a bot restart and is
    retried with backoff on a provider failure (settings.queue.types["question.llm"].max_attempts)."""
    from .queue import Queue

    row = conn.execute("SELECT llm_fails FROM questions WHERE id = ?", (qid,)).fetchone()
    Queue(conn, clock, cfg.settings.queue).enqueue(
        QUESTION_LLM, {"qid": qid}, idempotency_key=f"{QUESTION_LLM}:{qid}:{row[0] if row else 0}")


def run_llm_task(conn: sqlite3.Connection, clock: Clock, cfg: AppConfig, qid: int, router, kb) -> str:
    """The queue handler: an answer that passes the truth gate is saved; one that does not counts in
    llm_fails (no retry: the same facts give the same answer). A provider failure raises: retried."""
    note = llm_answer(conn, clock, cfg, qid, router, kb, raise_unavailable=True)
    ok = note.startswith("✅")
    conn.execute("UPDATE questions SET llm_queued_at = NULL, llm_fails = llm_fails + ? WHERE id = ?",
                 (0 if ok else 1, qid))
    return note
