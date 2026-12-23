"""S2 protected pool, shortlist cards, button actions, label rating, bot service commands."""
import json
from datetime import date

import yaml

from jobpipe.adapters.notifier.telegram import RecordingNotifier
from jobpipe.adapters.storage.db import open_db
from jobpipe.bot.app import BotService
from jobpipe.config.settings import ProtectedCfg, ProtectedEntry
from jobpipe.services import cards
from jobpipe.services import protected as prot
from jobpipe.services.events import create_entity, transition

from .conftest import REPO

POOL = ProtectedCfg(companies=[
    ProtectedEntry(name="IMC", aliases=["IMC Trading"], ats_tokens=["imc"], domains=["imc.com"]),
    ProtectedEntry(name="Old Co", until="2020-01-01"),
])


def test_pool_matches_name_alias_token_domain_and_respects_until():
    pool = prot.ProtectedPool(POOL, today=date(2026, 11, 27))
    assert pool.match("IMC Trading B.V.")
    assert pool.match("Someone", source="greenhouse", source_job_id="imc:123")
    assert pool.match("Someone", url="https://careers.imc.com/job/1")
    assert not pool.match("Someone", url="https://notimc.com/x")
    assert not pool.match("Old Co")
    assert not pool.match("Acme", "https://acme.io", "greenhouse", "acme:1")


def test_example_protected_yaml_loads():
    cfg = ProtectedCfg.model_validate(yaml.safe_load((REPO / "config.example" / "protected.yaml").read_text("utf-8")))
    pool = prot.ProtectedPool(cfg)
    assert pool.match("Hudson River Trading") and pool.match("x", source="greenhouse", source_job_id="wehrtyou:1")


def job(conn, clock, jid, company="Acme", state="shortlisted", score=85, protected=0, url=None):
    create_entity(conn, clock, "job", jid, columns={
        "source": "greenhouse", "kind": "ats", "company": company, "title": "C++ Engineer",
        "url": url or f"https://x/{jid}", "protected": protected,
    }, data={"label": {"score": score, "track": "hft", "visa": "explicit", "visa_evidence": "we sponsor",
                       "remote_scope": "n/a", "action": "apply_now", "reason": "fits",
                       "breakdown": {"level": 25, "stack": 25, "legal": 25, "comp": 2, "fresh": 8}}})
    for s in ("prefiltered", "labeled", "shortlisted", "skipped")[: ["prefiltered", "labeled", "shortlisted",
                                                                     "skipped"].index(state) + 1]:
        if s == "skipped":
            transition(conn, clock, "job", jid, "skipped")
        else:
            transition(conn, clock, "job", jid, s)
    return conn.execute("SELECT rowid FROM jobs WHERE id = ?", (jid,)).fetchone()[0]


def test_protect_and_unprotect_edit_yaml_and_mark_jobs(app_cfg, clock):
    conn = open_db(app_cfg.paths.db_path, clock)
    path = app_cfg.paths.config_dir / "protected.yaml"
    job(conn, clock, "gh:acme:1", company="Acme Corp")
    assert prot.protect(path, conn, clock, "Acme")
    assert not prot.protect(path, conn, clock, "acme")
    assert conn.execute("SELECT protected FROM jobs").fetchone()[0] == 1
    assert prot.load_file(path).companies[0].name == "Acme"
    assert prot.unprotect(path, conn, clock, "ACME")
    assert not prot.unprotect(path, conn, clock, "Acme")
    assert conn.execute("SELECT protected FROM jobs").fetchone()[0] == 0
    kinds = [r[0] for r in conn.execute("SELECT kind FROM events WHERE entity='protected'")]
    assert kinds == ["added", "removed"]


def test_cards_sent_once_above_threshold_or_protected(app_cfg, clock):
    conn = open_db(app_cfg.paths.db_path, clock)
    job(conn, clock, "a", score=90)
    job(conn, clock, "b", score=65)
    job(conn, clock, "c", score=20, protected=1, company="IMC")
    n = RecordingNotifier()
    assert cards.send_cards(conn, n, ["a", "b", "c"], min_score=80) == 2
    assert cards.send_cards(conn, n, ["a", "b", "c"], min_score=80) == 0
    assert "Оценка 90/100" in n.messages[0] and "«we sponsor»" in n.messages[0]
    assert n.buttons[0][0][0][1].startswith("j:go:")
    assert n.buttons[1][0][0][1].startswith("j:draft:") and n.messages[1].startswith("🛡")
    assert all(len(d.encode()) <= 64 for b in n.buttons for row in b for _, d in row)


def test_job_actions(app_cfg, clock):
    conn = open_db(app_cfg.paths.db_path, clock)
    r1 = job(conn, clock, "a")
    r2 = job(conn, clock, "b")
    r3 = job(conn, clock, "c", protected=1, company="IMC")
    assert "подача без тебя" in cards.handle_job_action(conn, clock, app_cfg, "go", r1)
    assert "уже создана" in cards.handle_job_action(conn, clock, app_cfg, "go", r1)
    app = conn.execute("SELECT state, idempotency_key, data_json FROM applications").fetchone()
    # «В работу» is the one decision: CV and letter need no second approval
    assert app[0] == "draft" and app[1] == "apply:acme:a" and json.loads(app[2]) == {"manual": False,
                                                                                     "approved_cv": True}
    assert "пропущена" in cards.handle_job_action(conn, clock, app_cfg, "skip", r2)
    assert conn.execute("SELECT state FROM jobs WHERE id='b'").fetchone()[0] == "skipped"
    assert "только черновик" in cards.handle_job_action(conn, clock, app_cfg, "go", r3)
    assert "подашь сам" in cards.handle_job_action(conn, clock, app_cfg, "draft", r3)
    assert "approved_cv" not in json.loads(conn.execute(
        "SELECT data_json FROM applications WHERE job_id='c'").fetchone()[0])     # protected: manual draft
    assert "добавлена в protected" in cards.handle_job_action(conn, clock, app_cfg, "prot", r1)
    assert "не найдена" in cards.handle_job_action(conn, clock, app_cfg, "go", 99999)


def test_auto_approve_threshold(app_cfg, clock):
    conn = open_db(app_cfg.paths.db_path, clock)
    gh = "https://boards.greenhouse.io/acme/jobs/"
    job(conn, clock, "hi", score=80, url=gh + "1")
    job(conn, clock, "edge", score=75, company="Beta", url=gh + "2")
    job(conn, clock, "low", score=74, company="Gamma", url=gh + "3")
    job(conn, clock, "prot", score=95, company="IMC", protected=1, url=gh + "4")
    job(conn, clock, "manual", score=90, company="Delta", url="https://delta.example/careers/5")
    conn.execute("UPDATE jobs SET source = 'wwr', kind = 'aggregator' WHERE id = 'manual'")
    assert cards.auto_approve(conn, clock, app_cfg) == (0, 0)                 # off by default
    app_cfg.policy.auto_approve_min_score = 75
    assert cards.auto_approve(conn, clock, app_cfg) == (3, 0)
    made = {r[0] for r in conn.execute("SELECT job_id FROM applications")}
    assert made == {"hi", "edge", "manual"}           # not below 75, not protected; any site (generic applier)
    assert json.loads(conn.execute("SELECT data_json FROM applications WHERE job_id='hi'").fetchone()[0])[
        "auto_approved"]
    assert all(json.loads(r[0])["approved_cv"] for r in conn.execute("SELECT data_json FROM applications"))
    job(conn, clock, "hi2", score=85, url=gh + "6")                           # Acme again
    assert cards.auto_approve(conn, clock, app_cfg) == (0, 0)                 # one auto application per company
    # an older ready application (made before this rule) above the threshold is approved too
    create_entity(conn, clock, "application", "app:low", columns={"job_id": "low", "idempotency_key": "k-low"},
                  data={"manual": False})
    conn.execute("UPDATE jobs SET data_json = json_set(data_json, '$.label.score', 76) WHERE id = 'low'")
    transition(conn, clock, "application", "app:low", "tailoring")
    transition(conn, clock, "application", "app:low", "ready")
    assert cards.auto_approve(conn, clock, app_cfg, create=False) == (0, 1)
    assert cards.auto_approve(conn, clock, app_cfg) == (0, 0)                 # nothing twice


def test_todo_queue_undo_and_summary(app_cfg, clock):
    conn = open_db(app_cfg.paths.db_path, clock)
    app_cfg.policy.auto_approve_min_score = 75
    gh = "https://boards.greenhouse.io/acme/jobs/"
    a = job(conn, clock, "a", score=70, url=gh + "1")
    b = job(conn, clock, "b", score=65, company="Beta", url=gh + "2")
    job(conn, clock, "auto", score=90, company="Gamma", url=gh + "3")          # goes by itself
    job(conn, clock, "low", score=40, company="Low", url=gh + "4")            # below todo_min_score
    p = job(conn, clock, "p", score=95, company="IMC", protected=1, url=gh + "5")
    job(conn, clock, "p2", score=50, company="Optiver", protected=1, url=gh + "6")
    assert [r["id"] for r in cards.todo_rows(conn, app_cfg)] == ["a", "b"]       # protected: own queue
    assert [r["id"] for r in cards.todo_rows(conn, app_cfg, protected=True)] == ["p", "p2"]
    text, btns = cards.todo_card(conn, app_cfg, protected=True)
    assert "Protected ждут решения: 2" in text and btns[0][0][1] == f"tp:draft:{p}"
    assert not any("Protect" in t for row in btns for t, _ in row)            # protect: command only
    cards.todo_later(conn, clock, p)                                          # «Позже»: to the end, kept
    assert [r["id"] for r in cards.todo_rows(conn, app_cfg, protected=True)] == ["p2", "p"]
    assert "снова первая" in cards.undo_job_action(conn, clock, app_cfg, "later", p)
    text, btns = cards.todo_card(conn, app_cfg)
    assert "Ждут решения: 2" in text and btns[0][0][1] == f"t:go:{a}"
    assert not any("Protect" in t for row in btns for t, _ in row)
    cards.handle_job_action(conn, clock, app_cfg, "skip", b)
    text, btns = cards.todo_card(conn, app_cfg, "⏭ Beta", ("skip", b))
    assert text.startswith("⏭ Beta") and btns[-1] == [("↩️ Вернуть", f"u:skip:{b}")]
    assert "снова ждёт" in cards.undo_job_action(conn, clock, app_cfg, "skip", b)
    assert conn.execute("SELECT state FROM jobs WHERE id='b'").fetchone()[0] == "shortlisted"
    cards.handle_job_action(conn, clock, app_cfg, "go", a)
    assert "a" not in [r["id"] for r in cards.todo_rows(conn, app_cfg)]
    assert "отозвана" in cards.undo_job_action(conn, clock, app_cfg, "go", a)
    assert "a" in [r["id"] for r in cards.todo_rows(conn, app_cfg)]
    assert "в работе" in cards.handle_job_action(conn, clock, app_cfg, "go", a)   # a fresh attempt
    assert conn.execute("SELECT count(*) FROM applications WHERE job_id='a'").fetchone()[0] == 2
    summary, sbtns = cards.label_summary(conn, app_cfg, ["auto", "b"])
    assert "Новых в шортлисте: 2" in summary and "сам (≥75): 1" in summary and sbtns[0][0][1] == "t:next:0"
    assert cards.label_summary(conn, app_cfg, []) is None


def test_bot_service_todo_taps_through_one_card(app_cfg, clock):
    conn = open_db(app_cfg.paths.db_path, clock)
    a = job(conn, clock, "a", score=70)
    job(conn, clock, "b", score=65, company="Beta")
    svc = BotService(app_cfg, clock)
    text, btns = svc.todo()
    assert "Ждут решения: 2" in text and btns[0][0][1] == f"t:go:{a}"
    text, btns = svc.todo("skip", a)
    assert "пропущена" in text and "Beta" in text and btns[-1] == [("↩️ Вернуть", f"u:skip:{a}")]
    text, _ = svc.undo("skip", a)
    assert "снова ждёт" in text and "Ждут решения: 2" in text


def test_dashboard_is_one_pinned_message_edited_in_place(app_cfg, clock):
    from jobpipe.services import dashboard

    conn = open_db(app_cfg.paths.db_path, clock)
    job(conn, clock, "a", score=70)
    n = RecordingNotifier()
    assert dashboard.refresh(conn, app_cfg, clock, n)
    assert len(n.posted) == 1 and n.pinned == [1000]
    text = n.posted[1000][0]
    assert text.startswith("📌 jobpipe") and "ждут решения: 1" in text and "Dry run" in text
    assert dashboard.refresh(conn, app_cfg, clock, n) and len(n.posted) == 1   # unchanged: nothing sent
    job(conn, clock, "b", score=66, company="Beta")
    assert dashboard.refresh(conn, app_cfg, clock, n) and len(n.posted) == 1   # edited in place
    assert "ждут решения: 2" in n.posted[1000][0]
    n.fail_edit = True                                                         # deleted by the owner
    job(conn, clock, "c", score=67, company="Gamma")
    assert dashboard.refresh(conn, app_cfg, clock, n) and len(n.posted) == 2 and n.pinned == [1000, 1001]
    assert not dashboard.refresh(conn, app_cfg, clock, object())               # notifier without editing


def test_rating_flow(app_cfg, clock):
    conn = open_db(app_cfg.paths.db_path, clock)
    rowid = job(conn, clock, "a")
    text, buttons = cards.next_rating_card(conn)
    assert "1/30" in text and buttons[0][0][1] == f"r:up:{rowid}"
    assert "1/1 (100%)" in cards.record_rating(conn, clock, rowid, "up")
    assert cards.next_rating_card(conn) is None


def test_bot_service_s2_commands(app_cfg, clock):
    conn = open_db(app_cfg.paths.db_path, clock)
    job(conn, clock, "a", company="Acme", score=91)
    conn.execute("INSERT INTO source_runs(source, started_at, status, fetched, new, kept, dropped) "
                 "VALUES ('hn', 'x', 'blocked', 0, 0, 0, 0)")
    svc = BotService(app_cfg, clock)
    assert "91 · Acme — C++ Engineer" in svc.shortlist_text()
    assert "shortlisted 1" in svc.funnel_text()
    assert "⚠️ hn: blocked" in svc.sources_text()
    assert "выключен" in svc.dryrun("hh", "off") and "Использование" in svc.dryrun("hh", "maybe")
    assert "добавлена" in svc.protect("Acme") and "убрана" in svc.unprotect("Acme")
    assert "Использование" in svc.protect("  ")


def test_cards_are_capped_per_run_best_first(tmp_path, clock):
    from jobpipe.adapters.notifier.telegram import RecordingNotifier
    from jobpipe.adapters.storage.db import open_db
    from jobpipe.services import cards
    from jobpipe.services.events import create_entity, transition

    conn = open_db(tmp_path / "c.db", clock)
    ids = []
    for i in range(15):
        jid = f"t:{i}"
        create_entity(conn, clock, "job", jid, columns={"source": "t", "kind": "ats", "company": f"Co{i}",
                                                       "title": "C++", "url": f"https://x/{i}", "protected": 1},
                      data={"label": {"score": i, "breakdown": {}}})
        for s in ("prefiltered", "labeled", "shortlisted"):
            transition(conn, clock, "job", jid, s)
        ids.append(jid)
    n = RecordingNotifier()
    assert cards.send_cards(conn, n, ids, 80, max_cards=10) == 10
    assert "Co14" in n.messages[0] and "ещё 5" in n.messages[-1]          # best score first, rest counted
    sent = [r[0] for r in conn.execute("SELECT id FROM jobs WHERE json_extract(data_json, '$.card_sent')")]
    assert "t:0" not in sent and len(sent) == 10


def test_dashboard_never_reposted_on_a_passing_edit_failure(app_cfg, clock):
    """A rate limit or "message is not modified" used to post and pin a new dashboard every time."""
    from jobpipe.adapters.notifier.telegram import RecordingNotifier
    from jobpipe.services import dashboard

    conn = open_db(app_cfg.paths.db_path, clock)
    n = RecordingNotifier()
    assert dashboard.refresh(conn, app_cfg, clock, n) and len(n.pinned) == 1
    n.edit = lambda *a, **k: None                                             # 429 / network
    conn.execute("UPDATE control SET value = 'x' WHERE key = ?", (dashboard.KEY_HASH,))
    assert dashboard.refresh(conn, app_cfg, clock, n)
    assert len(n.posted) == 1 and len(n.pinned) == 1


def test_telegram_edit_tells_unchanged_from_gone():
    import httpx

    from jobpipe.adapters.notifier.telegram import TelegramNotifier

    replies = iter([{"ok": False, "description": "Bad Request: message is not modified: same"},
                    {"ok": False, "description": "Bad Request: message to edit not found"},
                    {"ok": False, "description": "Too Many Requests: retry after 5"}])
    client = httpx.Client(transport=httpx.MockTransport(lambda req: httpx.Response(200, json=next(replies))))
    t = TelegramNotifier("t", 1, client=client)
    assert t.edit(5, "x") is True and t.edit(5, "x") is False and t.edit(5, "x") is None


def test_protected_queue_skips_noise_below_its_threshold(app_cfg, clock):
    conn = open_db(app_cfg.paths.db_path, clock)
    gh = "https://boards.greenhouse.io/acme/jobs/"
    job(conn, clock, "hi", score=50, company="IMC", protected=1, url=gh + "1")
    job(conn, clock, "lo", score=20, company="Optiver", protected=1, url=gh + "2")
    assert app_cfg.settings.label.protected_min_score == 35
    assert [r["id"] for r in cards.todo_rows(conn, app_cfg, protected=True)] == ["hi"]


def test_todo_hides_companies_whose_application_limit_is_used(app_cfg, clock):
    # The owner, 2026-12-07: a company over its limit is not even offered until the cooldown ends.
    conn = open_db(app_cfg.paths.db_path, clock)
    app_cfg.policy.auto_approve_min_score = None
    app_cfg.policy.company_caps = {"acme": {"max": 1, "days": 180}}
    gh = "https://boards.greenhouse.io/acme/jobs/"
    job(conn, clock, "sent", score=70, url=gh + "1")
    create_entity(conn, clock, "application", "app:sent", columns={"job_id": "sent", "idempotency_key": "k"})
    conn.execute("UPDATE applications SET state = 'applied'")
    job(conn, clock, "more", score=70, url=gh + "2")
    job(conn, clock, "beta", score=70, company="Beta", url=gh + "3")
    assert [r["id"] for r in cards.todo_rows(conn, app_cfg)] == ["beta"]


def test_protected_command_starts_again_from_the_highest_score(app_cfg, clock):
    conn = open_db(app_cfg.paths.db_path, clock)
    low = job(conn, clock, "low", company="IMC", score=60, protected=1)
    high = job(conn, clock, "high", company="IMC", score=90, protected=1)
    other = job(conn, clock, "other", score=90)
    cards.todo_later(conn, clock, high)
    cards.todo_later(conn, clock, other)
    assert [r["rowid"] for r in cards.todo_rows(conn, app_cfg, True)] == [low, high]
    service = BotService(app_cfg, clock)
    text, _ = service.todo("top", 0, True)
    assert "Оценка 90/100" in text
    assert [r["rowid"] for r in cards.todo_rows(conn, app_cfg, True)] == [high, low]
    assert conn.execute("SELECT json_extract(data_json, '$.later_at') FROM jobs WHERE rowid = ?",
                        (other,)).fetchone()[0]                  # the /todo queue keeps its own «Позже»


def test_one_automatic_application_per_company_in_cyrillic_too(app_cfg, clock):
    conn = open_db(app_cfg.paths.db_path, clock)
    app_cfg.policy.auto_approve_min_score = 75
    for i, company in enumerate(["Ромашка", "РОМАШКА ", "Acme", "ACME"]):
        job(conn, clock, f"j{i}", score=90 - i, company=company, url=f"https://boards.greenhouse.io/x/jobs/{i}")
    assert cards.auto_approve(conn, clock, app_cfg) == (2, 0)
    assert {r[0] for r in conn.execute("SELECT job_id FROM applications")} == {"j0", "j2"}


def test_a_card_without_its_letter_file_or_link_is_still_shown(app_cfg, clock):
    conn = open_db(app_cfg.paths.db_path, clock)
    job(conn, clock, "x", score=80, company="Acme", url="https://x.example/1")
    conn.execute("UPDATE jobs SET url = NULL")
    create_entity(conn, clock, "application", "app:x", columns={"job_id": "x", "idempotency_key": "k"},
                  data={"artifacts": {"letter": "/gone/letter.md"}})
    assert "(файла письма нет: letter.md)" in cards.application_card_text(conn, "app:x")[0]


def test_a_posting_without_a_company_is_not_protected_by_an_empty_name(app_cfg, conn, clock):
    conn.execute("INSERT INTO jobs(id, state, company, title, created_at, updated_at) "
                 "VALUES ('x:1', 'shortlisted', NULL, 'Engineer', '', '')")
    rowid = conn.execute("SELECT rowid FROM jobs WHERE id = 'x:1'").fetchone()[0]
    assert "не указана компания" in cards.handle_job_action(conn, clock, app_cfg, "prot", rowid)
    assert not (app_cfg.paths.config_dir / "protected.yaml").exists() or \
        all(e.name for e in prot.load_file(app_cfg.paths.config_dir / "protected.yaml").companies)
