"""Form questions the KB could not answer: asked once, saved to kb/answers.yaml, applications refilled."""
import json
import shutil

from jobpipe.adapters.storage.db import open_db
from jobpipe.bot.app import BotService
from jobpipe.services import kb as kbmod
from jobpipe.services import questions
from jobpipe.services.events import create_entity, transition

from .conftest import REPO

Q = {"label": "Have you ever interviewed at Anthropic before?", "kind": "combobox", "required": True,
     "options": ["Yes", "No"]}


def setup_kb(app_cfg):
    shutil.copytree(REPO / "config.example" / "kb", app_cfg.paths.home / "kb", dirs_exist_ok=True)


def parked_app(conn, clock, app_id):
    create_entity(conn, clock, "job", "j", columns={"source": "greenhouse", "kind": "ats", "company": "Anthropic",
                                                    "title": "Eng", "url": "https://x/1"})
    create_entity(conn, clock, "application", app_id, columns={"job_id": "j", "idempotency_key": app_id},
                  data={"dry_run_done": True, "form": {"unanswered": [Q]}})
    for s in ("tailoring", "ready", "filling", "awaiting_approval"):
        transition(conn, clock, "application", app_id, s)


def test_pattern_generalises_the_company():
    p = questions.pattern_for("Have you ever interviewed at Anthropic  before? *", "Anthropic")
    import re
    assert re.search(p, "have you ever interviewed at OpenAI before?", re.I)
    assert not re.search(p, "have you ever worked at OpenAI before?", re.I)


def test_asked_once_not_for_optional_or_salary(app_cfg, clock):
    conn = open_db(app_cfg.paths.db_path, clock)
    new = questions.record(conn, clock, "app:1", "Anthropic", [
        Q, {"label": "Website", "kind": "text", "required": False},
        {"label": "Expected salary", "kind": "text", "required": True}])
    assert len(new) == 1
    assert questions.record(conn, clock, "app:2", "OpenAI", [
        {**Q, "label": "Have you ever interviewed at OpenAI before?"}]) == []          # same question
    row = conn.execute("SELECT app_ids_json FROM questions").fetchone()
    assert json.loads(row[0]) == ["app:1", "app:2"]
    text, buttons = questions.card(conn, new[0], "Anthropic")
    assert "interviewed at Anthropic" in text and buttons[0] == [("Yes", f"q:a:{new[0]}:0")]


def test_answer_saved_to_kb_and_applications_refilled(app_cfg, clock):
    setup_kb(app_cfg)
    conn = open_db(app_cfg.paths.db_path, clock)
    parked_app(conn, clock, "app:1")
    [qid] = questions.record(conn, clock, "app:1", "Anthropic", [Q])
    out = questions.answer(conn, clock, app_cfg, qid, "No")
    assert "Запомнил" in out and "1" in out
    kb = kbmod.load(app_cfg.paths.home / "kb")
    assert kb.answer_for("Have you ever interviewed at Stripe before?").answer == "No"
    assert kb.answer_for("Are you open to relocation?").topic == "relocation"     # older answers still work
    row = conn.execute("SELECT state, data_json FROM applications WHERE id = 'app:1'").fetchone()
    assert row[0] == "ready" and "dry_run_done" not in json.loads(row[1])
    assert "asked as: Have you ever interviewed" in (app_cfg.paths.home / "kb" / "answers.yaml").read_text("utf-8")


def test_most_specific_answer_wins(app_cfg):
    setup_kb(app_cfg)
    kb = kbmod.load(app_cfg.paths.home / "kb")
    exact = questions.pattern_for("Are you open to relocation for this role?")
    kb.answers.append(kbmod.Answer(topic="form", question_patterns=[exact], answer="Yes"))
    assert kb.answer_for("Are you open to relocation for this role?").answer == "Yes"


def test_bot_text_answer_and_skip(app_cfg, clock):
    setup_kb(app_cfg)
    conn = open_db(app_cfg.paths.db_path, clock)
    [qid] = questions.record(conn, clock, "app:1", "Acme", [
        {"label": "What address will you work from?", "kind": "text", "required": True}])
    svc = BotService(app_cfg, clock)
    assert "следующим сообщением" in svc.question("t", qid)
    assert svc.question_text_pending()
    assert "Запомнил" in svc.question_text("Almaty, Kazakhstan") and not svc.question_text_pending()
    [q2] = questions.record(conn, clock, "app:1", "Acme", [{"label": "AI policy?", "kind": "text", "required": True}])
    assert "не отвечаю" in svc.question("x", q2)
