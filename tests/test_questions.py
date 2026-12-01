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
    text, buttons = questions.next_card(conn, clock, app_cfg)
    assert "Вопрос 1 из 1" in text and "interviewed at Anthropic" in text
    assert buttons[0] == [("Yes", f"q:a:{new[0]}:0")]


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
    assert "следующим сообщением" in svc.question("t", qid)[0]
    assert svc.question_text_pending()
    text, _ = svc.question_text("Almaty, Kazakhstan")
    assert "Запомнил" in text and not svc.question_text_pending()
    [q2] = questions.record(conn, clock, "app:1", "Acme", [{"label": "AI policy?", "kind": "text", "required": True}])
    text, _ = svc.question("x", q2)
    assert "не отвечаю" in text and "Вопросов нет" in text


def test_queue_is_one_message_later_moves_back_and_known_answers_close(app_cfg, clock):
    setup_kb(app_cfg)
    conn = open_db(app_cfg.paths.db_path, clock)
    labels = ("What percentage of time do you enjoy coding?", "SMS consent?",
              "How many years of industry experience do you have?")
    a, _b, known = (questions.record(conn, clock, "app:1", "Acme",
                                     [{"label": lbl, "kind": "text", "required": True}])[0] for lbl in labels)
    svc = BotService(app_cfg, clock)
    text, _ = svc.question("next")
    assert "Вопрос 1 из 2" in text and "percentage" in text           # years: from the roles, not asked
    assert conn.execute("SELECT state FROM questions WHERE id = ?", (known,)).fetchone()[0] == "answered"
    clock.advance(1)
    text, _ = svc.question("n", a)                                      # «Позже»: to the end of the queue
    assert "SMS consent" in text


def test_take_home_exercises_are_not_owner_questions(app_cfg, clock):
    conn = open_db(app_cfg.paths.db_path, clock)
    assert questions.record(conn, clock, "app:1", "Acme", [
        {"label": "Exercise Submission (Shared URL)", "kind": "url", "required": True}]) == []


def test_llm_answer_saved_only_when_the_truth_gate_passes(app_cfg, clock):
    setup_kb(app_cfg)
    conn = open_db(app_cfg.paths.db_path, clock)
    kb = kbmod.load(app_cfg.paths.home / "kb")

    class Router:
        def __init__(self, text):
            self.text = text

        def complete(self, task, variables, schema=None, personal=False):
            assert task == "form_answer" and personal
            return type("C", (), {"data": schema(answer=self.text)})()

    [q1] = questions.record(conn, clock, "app:1", "Acme", [
        {"label": "Tell us about a project you are proud of", "kind": "textarea", "required": True}])
    bad = questions.llm_answer(conn, clock, app_cfg, q1, Router("I spent 9 years at Google."), kb)
    assert "не сохраняю" in bad and questions.open_ids(conn) == [q1]
    good = kb.facts[0].statement
    assert "Запомнил" in questions.llm_answer(conn, clock, app_cfg, q1, Router(good), kb)
    assert questions.open_ids(conn) == []
    text, _buttons = questions.next_card(conn, clock, app_cfg)
    assert "Вопросов нет" in text


def test_llm_button_on_text_questions_only(app_cfg, clock):
    conn = open_db(app_cfg.paths.db_path, clock)
    questions.record(conn, clock, "app:1", "Acme", [{"label": "Why us?", "kind": "textarea", "required": True}])
    _, buttons = questions.next_card(conn, clock, app_cfg)
    assert any("LLM" in t for row in buttons for t, _ in row)
