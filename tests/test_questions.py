"""Form questions the KB could not answer: asked once, saved to kb/answers.yaml, applications refilled."""
import json
import shutil

from jobpipe.adapters.storage.db import open_db
from jobpipe.bot.app import BotService
from jobpipe.services import kb as kbmod
from jobpipe.services import questions
from jobpipe.services.events import create_entity, transition
from jobpipe.services.forms import FormField, resolve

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


def test_a_date_question_takes_only_an_answer_the_date_field_takes(app_cfg, clock):
    """«Tomorrow» was saved, refused by the form's date field, asked again and answered again by the sweep from the
    saved words: 15 fills of one form in five hours (2026-12-24)."""
    setup_kb(app_cfg)
    conn = open_db(app_cfg.paths.db_path, clock)
    parked_app(conn, clock, "app:1")
    label = "What is the first day you would like to be at your desk?"
    [qid] = questions.record(conn, clock, "app:1", "Anthropic", [{"label": label, "kind": "date", "required": True}])
    questions.save_answer(app_cfg, questions.pattern_for(label), label, "When the stars align")
    assert questions.sweep(conn, clock, app_cfg, kbmod.load(app_cfg.paths.home / "kb")) == 0      # still open
    assert "Не понял дату" in questions.answer(conn, clock, app_cfg, qid, "as you wish")
    assert "Не понял дату" in questions.answer(conn, clock, app_cfg, qid, "01.02.2020")
    assert "Запомнил" in questions.answer(conn, clock, app_cfg, qid, "Tomorrow")
    field = FormField(key="#d", label=label, kind="date", required=True)
    res = resolve([field], kbmod.load(app_cfg.paths.home / "kb"), app_cfg.policy, job_country=None)
    assert res.answers and not res.unanswered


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
    questions.sweep(conn, clock, app_cfg, kbmod.load(app_cfg.paths.home / "kb"))   # the apply run's sweep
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


class BatchRouter:
    """Answers form_answer_batch with a script: {question label substring: item fields}."""

    def __init__(self, script, fail=False):
        self.script, self.fail, self.calls = script, fail, []

    def complete(self, task, variables, schema=None, personal=False):
        from jobpipe.services.llm_router import LLMUnavailable

        assert task == "form_answer_batch" and personal
        self.calls.append(variables)
        if self.fail:
            raise LLMUnavailable(task, ["quota"])
        qs = json.loads(variables["questions"])
        items = []
        for q in qs:
            hit = next((v for k, v in self.script.items() if k in q["question"]), {"source": "unknown"})
            items.append({"id": q["id"], **hit})
        return type("C", (), {"data": schema(items=items)})()


def _saved_index(kb, topic):
    return next(i for i, a in enumerate(kb.answers) if a.topic == topic)


def test_batch_reuses_saved_answers_and_facts_one_call(app_cfg, clock):
    setup_kb(app_cfg)
    conn = open_db(app_cfg.paths.db_path, clock)
    kb = kbmod.load(app_cfg.paths.home / "kb")
    parked_app(conn, clock, "app:1")
    fact = kb.facts[0]
    questions.record(conn, clock, "app:1", "Anthropic", [
        {"label": "How soon could you join us after an offer?", "kind": "text", "required": True},
        {"label": "Describe a hard problem you solved", "kind": "textarea", "required": True},
        {"label": "Favourite colour?", "kind": "text", "required": True}])
    router = BatchRouter({
        "How soon": {"source": "saved", "saved": _saved_index(kb, "notice_period")},
        "hard problem": {"source": "facts", "answer": fact.statement, "evidence": [fact.id]}})
    out = questions.auto_answer(conn, clock, app_cfg, router, kb)
    assert len(router.calls) == 1                                   # one request for the whole batch
    assert out == {"tried": 3, "answered": 2, "for_owner": 1, "error": None, "by_rule": 0}
    kb2 = kbmod.load(app_cfg.paths.home / "kb")
    assert kb2.answer_for("How soon could you join us after an offer?").answer == "Two weeks after signing the offer."
    assert [r[0] for r in conn.execute("SELECT label FROM questions WHERE state = 'open'")] == ["Favourite colour?"]
    assert questions.auto_answer(conn, clock, app_cfg, router, kb)["tried"] == 0   # tried once only


def test_batch_never_writes_sensitive_or_unbacked_answers(app_cfg, clock):
    setup_kb(app_cfg)
    conn = open_db(app_cfg.paths.db_path, clock)
    kb = kbmod.load(app_cfg.paths.home / "kb")
    questions.record(conn, clock, "app:1", "Acme", [
        {"label": "What is your notice period?", "kind": "text", "required": True},
        {"label": "Tell us about your Kubernetes work", "kind": "textarea", "required": True},
        {"label": "Do you know Haskell?", "kind": "radio", "required": True, "options": ["Yes", "No"]}])
    router = BatchRouter({
        "notice period": {"source": "facts", "answer": "One month.", "evidence": [kb.facts[0].id]},
        "Kubernetes": {"source": "facts", "answer": "I ran Kubernetes at Google for 9 years.",
                       "evidence": [kb.facts[0].id]},
        "Haskell": {"source": "facts", "answer": "Yes", "evidence": []}})
    out = questions.auto_answer(conn, clock, app_cfg, router, kb)
    assert out["answered"] == 0 and out["for_owner"] == 3


def test_batch_never_picks_an_option_on_its_own(app_cfg, clock):
    """ADR 0044: the LLM saved «referred by a senior leader: Yes», «2 to 5 years as a Solutions Engineer» and a
    sanctions checkbox into the owner's answers; none of it was checkable."""
    setup_kb(app_cfg)
    conn = open_db(app_cfg.paths.db_path, clock)
    kb = kbmod.load(app_cfg.paths.home / "kb")
    kb.answers += [
        kbmod.Answer(topic="form", question_patterns=[r"^how many years of experience do you have as a software "
                                                      r"engineer\?$"], answer="3 years"),
        kbmod.Answer(topic="form", question_patterns=[r"^can you work onsite at our kings cross office 2 days a "
                                                      r"week\?$"], answer="Yes"),
        kbmod.Answer(topic="form", question_patterns=[r"^do you now require visa sponsorship\?$"], answer="Yes")]
    years, office, visa = (len(kb.answers) - 3 + i for i in range(3))
    yn = ["Yes", "No"]
    questions.record(conn, clock, "app:1", "Acme", [
        {"label": "Were you referred to this position by a senior leader?", "kind": "combobox", "required": True,
         "options": yn},
        {"label": "How many years of experience do you have as a Solutions Engineer?", "kind": "radio",
         "required": True, "options": ["0-1 years", "2 to 5 years", "3 years"]},
        {"label": "Can you work onsite at our Sunnyvale office 2 days a week?", "kind": "buttons", "required": True,
         "options": yn},
        {"label": "Will you require visa sponsorship in the country you reside in?", "kind": "buttons",
         "required": True, "options": yn},
        {"label": "Years of Rust in production", "kind": "text", "required": True}])
    router = BatchRouter({
        "referred": {"source": "facts", "answer": "Yes", "evidence": [kb.facts[0].id]},
        "Solutions": {"source": "saved", "saved": years, "answer": "2 to 5 years"},
        "Sunnyvale": {"source": "saved", "saved": office, "answer": "Yes"},
        "visa": {"source": "saved", "saved": visa, "answer": "Yes"},
        "Rust": {"source": "facts", "answer": "3 years", "evidence": [kb.facts[0].id]}})
    out = questions.auto_answer(conn, clock, app_cfg, router, kb)
    assert out["answered"] == 0 and out["for_owner"] == 5


def test_batch_repeats_a_saved_answer_to_the_same_question(app_cfg, clock):
    setup_kb(app_cfg)
    conn = open_db(app_cfg.paths.db_path, clock)
    kb = kbmod.load(app_cfg.paths.home / "kb")
    kb.answers.append(kbmod.Answer(topic="form", question_patterns=[r"^can you work onsite at our kings cross office "
                                                                   r"2 days a week\?$"], answer="Yes"))
    parked_app(conn, clock, "app:1")
    questions.record(conn, clock, "app:1", "Acme", [
        {"label": "Can you work onsite at our Kings Cross office 2 days per week?", "kind": "buttons",
         "required": True, "options": ["Yes", "No"]}])
    router = BatchRouter({"Kings": {"source": "saved", "saved": len(kb.answers) - 1}})
    assert questions.auto_answer(conn, clock, app_cfg, router, kb)["answered"] == 1


def test_batch_failure_leaves_questions_for_the_next_run(app_cfg, clock):
    setup_kb(app_cfg)
    conn = open_db(app_cfg.paths.db_path, clock)
    kb = kbmod.load(app_cfg.paths.home / "kb")
    questions.record(conn, clock, "app:1", "Acme", [{"label": "Why?", "kind": "text", "required": True}])
    out = questions.auto_answer(conn, clock, app_cfg, BatchRouter({}, fail=True), kb)
    assert out["tried"] == 0 and out["error"] and questions.untried(conn) == 1


def test_owner_hears_only_what_the_batch_left(app_cfg, clock):
    from jobpipe.services import apply

    setup_kb(app_cfg)
    conn = open_db(app_cfg.paths.db_path, clock)
    kb = kbmod.load(app_cfg.paths.home / "kb")
    questions.record(conn, clock, "app:1", "Acme", [
        {"label": "Are you open to relocation to Berlin?", "kind": "text", "required": True},
        {"label": "Favourite colour?", "kind": "text", "required": True}])
    sent = []
    notifier = type("N", (), {"send": lambda self, text, **kw: sent.append(text)})()
    apply.answer_questions(conn, clock, app_cfg, notifier,
                           BatchRouter({"relocation": {"source": "saved", "saved": _saved_index(kb, "relocation")}}),
                           kb)
    assert len(sent) == 1 and "Favourite colour" in sent[0] and "Ответил сам" in sent[0]


def test_batch_sends_only_the_closest_saved_answers():
    saved = [("form", f"unrelated topic number {i}", "x") for i in range(60)] + \
        [("notice_period", "notice period", "Two weeks.")]
    near = questions._closest_saved(saved, ["What is your notice period?"], k=5)
    assert len(near) == 5 and 60 in near


def test_wrong_answer_is_undone_and_asked_again(app_cfg, clock):
    setup_kb(app_cfg)
    conn = open_db(app_cfg.paths.db_path, clock)
    svc = BotService(app_cfg, clock)
    [qid] = questions.record(conn, clock, "app:1", "Snowflake", [
        {"label": "Have you worked at Snowflake in the past?", "kind": "buttons", "required": True,
         "options": ["Yes", "No"]}])
    _text, buttons = svc.question("a", qid, 0)                          # «Yes» by mistake
    assert ("↩️ Отменить ответ", f"q:u:{qid}") in [b for row in buttons for b in row]
    assert kbmod.load(app_cfg.paths.home / "kb").answer_for("Have you worked at Snowflake in the past?")
    text, _ = svc.question("u", qid)
    assert "отменён" in text and "Snowflake" in text and "Вопрос 1 из 1" in text
    assert kbmod.load(app_cfg.paths.home / "kb").answer_for("Have you worked at Snowflake in the past?") is None
    svc.question("a", qid, 1)
    assert kbmod.load(app_cfg.paths.home / "kb").answer_for("Have you worked at Snowflake in the past?").answer == "No"


def test_the_only_saved_answer_can_be_undone(app_cfg):
    kb = app_cfg.paths.home / "kb"
    setup_kb(app_cfg)
    (kb / "answers.yaml").unlink()
    questions.save_answer(app_cfg, "why us", "Why us?", "line one\n  note: null\nline two")
    assert kbmod.load(kb).answers[0].answer == "line one\n  note: null\nline two"
    assert questions._remove_answer(app_cfg, "why us")
    assert kbmod.load(kb).answers == []
    questions.save_answer(app_cfg, "why us", "Why us?", "x")
    assert len(kbmod.load(kb).answers) == 1


def test_worked_at_answers_stay_with_their_company():
    import re
    p = questions.pattern_for("Have you worked at Snowflake in the past?", "Snowflake")
    assert re.search(p, "have you worked at snowflake in the past?", re.I)
    assert not re.search(p, "have you worked at stripe in the past?", re.I)


def test_llm_tap_moves_on_at_once_and_stops_after_failures(app_cfg, clock, monkeypatch):
    setup_kb(app_cfg)
    conn = open_db(app_cfg.paths.db_path, clock)
    svc = BotService(app_cfg, clock)
    q1, q2 = (questions.record(conn, clock, "app:1", "Acme", [{"label": lbl, "kind": "textarea", "required": True}])[0]
              for lbl in ("Tell us about a hard bug", "Why Acme?"))
    monkeypatch.setattr("threading.Thread.start", lambda self: None)            # no dashboard thread
    text, _ = svc.question("l", q1)
    assert "в фоне" in text and "Why Acme" in text                              # the next one, at once
    task = conn.execute("SELECT type, payload_json FROM tasks WHERE type = 'question.llm'").fetchone()
    assert task and json.loads(task[1]) == {"qid": q1}                         # a queue task: survives a restart
    conn.execute("UPDATE questions SET llm_queued_at = NULL, llm_fails = ? WHERE id = ?",
                 (app_cfg.policy.question_llm_max_fails, q1))
    svc.question("x", q2)                                                       # q1 is first again
    _text, buttons = questions.next_card(conn, clock, app_cfg)
    assert not any("LLM" in t for row in buttons for t, _ in row)               # no third try


def test_text_for_a_question_wins_over_an_old_code_prompt(app_cfg, clock):
    from datetime import timedelta

    from jobpipe.api.worker import CODE_PENDING, CODE_SINCE
    from jobpipe.clock import iso
    from jobpipe.services import control

    setup_kb(app_cfg)
    conn = open_db(app_cfg.paths.db_path, clock)
    svc = BotService(app_cfg, clock)
    control.set_flag(conn, clock, CODE_PENDING, "https://x/job", actor="worker")
    control.set_flag(conn, clock, CODE_SINCE, iso(clock.now() - timedelta(minutes=40)), actor="worker")
    assert not svc.code_pending()                                     # 40 minutes old: not a live prompt
    control.set_flag(conn, clock, CODE_SINCE, iso(clock.now()), actor="worker")
    assert svc.code_pending()


def test_llm_queue_task_retries_provider_failures_and_counts_bad_answers(app_cfg, clock):
    from jobpipe.services.llm_router import LLMUnavailable

    setup_kb(app_cfg)
    conn = open_db(app_cfg.paths.db_path, clock)
    kb = kbmod.load(app_cfg.paths.home / "kb")
    [qid] = questions.record(conn, clock, "app:1", "Acme", [{"label": "Why Acme?", "kind": "textarea",
                                                             "required": True}])

    class Down:
        def complete(self, *a, **k):
            raise LLMUnavailable("form_answer", ["groq: 503"])

    class Liar:
        def complete(self, task, variables, schema=None, personal=False):
            return type("C", (), {"data": schema(answer="I spent 9 years at Google.")})()

    import pytest as _pytest
    with _pytest.raises(LLMUnavailable):                                       # the runner retries it
        questions.run_llm_task(conn, clock, app_cfg, qid, Down(), kb)
    questions.run_llm_task(conn, clock, app_cfg, qid, Liar(), kb)              # truth gate: counted, no retry
    assert tuple(conn.execute("SELECT llm_fails, state FROM questions WHERE id = ?", (qid,)).fetchone()) == (1, "open")


def test_skipped_question_is_asked_again_for_a_new_application(app_cfg, clock):
    from jobpipe.adapters.storage.db import open_db
    from jobpipe.services import questions

    conn = open_db(app_cfg.paths.db_path, clock)
    f = {"key": "#p", "label": "Pronouns", "kind": "text", "required": True, "options": []}
    [qid] = questions.record(conn, clock, "app:a", "Acme", [f])
    conn.execute("UPDATE questions SET state = 'skipped' WHERE id = ?", (qid,))
    assert questions.record(conn, clock, "app:b", "Sentry", [f]) == [qid]
    assert conn.execute("SELECT state FROM questions WHERE id = ?", (qid,)).fetchone()[0] == "open"


def test_answer_that_fits_no_option_is_asked_again_and_device_assignment_is_not_a_test_task(app_cfg, clock):
    from jobpipe.adapters.storage.db import open_db
    from jobpipe.services import questions

    conn = open_db(app_cfg.paths.db_path, clock)
    heard = {"key": "#h", "label": "Where did you first hear about this role?", "kind": "combobox",
             "required": True, "options": ["LinkedIn", "Other job boards", "Referral"]}
    [qid] = questions.record(conn, clock, "app:a", "Acme", [heard])
    conn.execute("UPDATE questions SET state = 'answered', answer = 'Parsed from web' WHERE id = ?", (qid,))
    assert questions.record(conn, clock, "app:a", "Acme", [heard]) == [qid]       # same app, still unfit
    row = conn.execute("SELECT state, options_json FROM questions WHERE id = ?", (qid,)).fetchone()
    assert row["state"] == "open" and "Other job boards" in row["options_json"]
    assert not questions.WORK_ITEM.search("How much hands-on experience do you have owning IT asset management "
                                          "for a device fleet (inventory, assignment, refresh, disposal)?")
    assert questions.WORK_ITEM.search("Exercise Submission (Shared URL)")
    assert questions.WORK_ITEM.search("Please complete the take-home assignment")


def test_typed_answer_must_fit_the_options(app_cfg, clock):
    from jobpipe.adapters.storage.db import open_db
    from jobpipe.services import questions

    conn = open_db(app_cfg.paths.db_path, clock)
    f = {"key": "#m", "label": "How did you perform in mathematics at high school?", "kind": "combobox",
         "required": True, "options": ["Cannot recall", "Top 50% at school", "Top 20% at school"]}
    [qid] = questions.record(conn, clock, "app:a", "Canonical", [f])
    assert "нет" in questions.answer(conn, clock, app_cfg, qid, "Good")
    assert conn.execute("SELECT state FROM questions WHERE id = ?", (qid,)).fetchone()[0] == "open"


def test_multi_choice_question_is_ticked_in_the_bot(app_cfg, clock):
    from jobpipe.adapters.storage.db import open_db
    from jobpipe.services import questions

    conn = open_db(app_cfg.paths.db_path, clock)
    import shutil

    from .conftest import REPO

    shutil.copytree(REPO / "config.example" / "kb", app_cfg.paths.home / "kb", dirs_exist_ok=True)
    f = {"key": '[name="question_1[]"]', "label": "Which countries could you work in?", "kind": "checkboxes",
         "required": True, "options": ["Germany", "Poland", "Spain"]}
    [qid] = questions.record(conn, clock, "app:a", "Stripe", [f])
    text, buttons = questions.next_card(conn, clock, app_cfg)
    assert "несколько" in text and buttons[0][0][1] == f"q:m:{qid}:0"
    questions.toggle(conn, clock, qid, 0)
    questions.toggle(conn, clock, qid, 2)
    assert "✅ Germany" in questions.next_card(conn, clock, app_cfg)[1][0][0][0]
    assert questions.answer_selection(conn, clock, app_cfg, qid).startswith("✅")
    assert conn.execute("SELECT answer FROM questions WHERE id = ?", (qid,)).fetchone()[0] == "Germany; Spain"


def test_llm_saying_it_does_not_know_is_not_saved_and_rules_answer_stripe(app_cfg, clock):
    import shutil

    from jobpipe.adapters.storage.db import open_db
    from jobpipe.config.settings import PolicyCfg
    from jobpipe.services import kb as kbmod
    from jobpipe.services import questions
    from jobpipe.services.derive import derive

    from .conftest import REPO

    shutil.copytree(REPO / "config.example" / "kb", app_cfg.paths.home / "kb", dirs_exist_ok=True)
    kb = kbmod.load(app_cfg.paths.home / "kb")
    conn = open_db(app_cfg.paths.db_path, clock)
    f = {"key": "#t", "label": "Tell us about your bonus history", "kind": "text", "required": True, "options": []}
    [qid] = questions.record(conn, clock, "app:a", "Stripe", [f])
    out = questions.answer(conn, clock, app_cfg, qid, "The provided facts do not mention a bonus.", by_owner=False)
    assert "не знает" in out
    assert conn.execute("SELECT state FROM questions WHERE id = ?", (qid,)).fetchone()[0] == "open"
    p = PolicyCfg()
    assert derive("If located in the US, in what city and state do you reside?", "text", [], kb, p).startswith(
        "Not applicable")
    jobs = [r for r in kb.roles if r.kind == "job"]
    if jobs:
        assert derive("Who is your current or previous employer?", "text", [], kb, p) in {r.employer for r in jobs}
    assert derive("Do you opt-in to receive WhatsApp messages from Stripe Recruiting?", "radio", ["Yes", "No"],
                  kb, p) == "No"
