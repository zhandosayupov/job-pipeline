"""hh read by the laptop worker: search URLs, page parser, collector queue/ingest, worker scan."""
import html
import json

import pytest

from jobpipe.adapters.http import FetchError
from jobpipe.adapters.sources.russian import hh_search_urls, parse_hh_search
from jobpipe.config.settings import SourceCfg, SourcesCfg
from jobpipe.services.collect import WEB_SCAN
from jobpipe.services.queue import Queue
from jobpipe.worker.agent import Worker, WorkerCfg

from .test_collect_digest import setup  # noqa: F401 - fixture

STATE = {"vacancySearchResult": {"vacancies": [
    {"vacancyId": 101, "name": "C++ Developer", "company": {"visibleName": "Acme"},
     "area": {"name": "Алматы"}, "compensation": {"from": 900000, "currencyCode": "KZT"},
     "snippet": {"req": "Low latency <highlighttext>C++</highlighttext>."},
     "publicationTime": {"$": "2026-11-30T10:00:00+05:00"}, "@workSchedule": "remote",
     "links": {"desktop": "https://hh.kz/vacancy/101?query=c"}},
    {"vacancyId": 102, "name": "Java Developer", "company": {"name": "Beta"},
     "compensation": {"noCompensation": True}},
]}}


def page(state=STATE):
    return f'<html><template id="HH-Lux-InitialState">{html.escape(json.dumps(state))}</template></html>'


def test_search_urls_cover_areas_queries_and_pages():
    urls = hh_search_urls({"areas": ["kz", "ru"], "queries": ["c++"], "max_pages": 2})
    assert len(urls) == 4 and urls[0].startswith("https://hh.kz/search/vacancy?") and "area=40" in urls[0]
    assert urls[-1].startswith("https://hh.ru/") and "page=1" in urls[-1]


def test_parser_reads_the_page_state():
    a, b = parse_hh_search(page(), "https://hh.kz/search/vacancy?text=c")
    assert (a.source_job_id, a.company, a.url, a.remote, a.country) == \
        ("101", "Acme", "https://hh.kz/vacancy/101", "удалённо", "KZ")
    assert a.salary_text == "от 900000 KZT" and "C++" in a.description and a.posted_at.startswith("2026-11-30")
    assert b.salary_text is None and b.remote is None and b.company == "Beta"   # unknown stays null


@pytest.mark.parametrize("bad", ["<html>login</html>", '<template id="HH-Lux-InitialState">{}</template>'])
def test_parser_refuses_unknown_pages(bad):
    with pytest.raises(FetchError):
        parse_hh_search(bad)


def test_collector_queues_once_an_hour_and_ingests_pages(setup, app_cfg, clock):  # noqa: F811
    conn, _notifier, make = setup
    c = make("hh")
    app_cfg.sources = SourcesCfg(sources={"hh": SourceCfg(enabled=True, params={"via": "worker", "max_pages": 1})})
    c.run()
    c.run()
    rows = conn.execute("SELECT payload_json FROM tasks WHERE type = ?", (WEB_SCAN,)).fetchall()
    assert len(rows) == 1 and json.loads(rows[0][0])["urls"]
    res = c.ingest_web_scan("hh", [{"url": "https://hh.kz/search/vacancy", "html": page()},
                                   {"url": "https://hh.kz/search/vacancy?page=1", "error": "Timeout"}])
    assert res.fetched == 2 and res.status == "partial"
    assert conn.execute("SELECT count(*) FROM jobs WHERE source = 'hh'").fetchone()[0] == 2


def test_captcha_page_is_blocked_not_bypassed(setup):  # noqa: F811
    _conn, _notifier, make = setup
    res = make("hh").ingest_web_scan("hh", [{"url": "u", "error": "captcha or bot check: left for the owner"}])
    assert res.status == "blocked" and res.new == 0


class FakePage:
    def __init__(self, htmls):
        self.htmls, self.opened, self.closed = list(htmls), [], False

    def goto(self, url):
        self.opened.append(url)

    def wait(self, s):
        pass

    def html(self):
        return self.htmls.pop(0)

    def close(self):
        self.closed = True


class FakeClient:
    def __init__(self):
        self.sent = None

    def post(self, path, files):
        self.sent = json.loads(files[0][1][1])

        class R:
            def raise_for_status(self):
                pass

            def json(self):
                return {"outcome": "ok"}
        return R()


class FakeCore:
    def __init__(self):
        self.client = FakeClient()


def test_worker_scan_sends_the_state_and_stops_at_a_captcha():
    fp = FakePage([page() + "<div>tail</div>", "<p>Подтвердите, что вы не робот</p>", "never"])
    core = FakeCore()
    w = Worker(WorkerCfg(core_url="http://x", token="t"), {}, core, lambda platform: fp, sleep=lambda s: None)
    w.handle({"task_id": 7, "type": WEB_SCAN, "source": "hh", "platform": "hh", "urls": ["u1", "u2", "u3"]})
    pages = core.client.sent["result"]["pages"]
    assert fp.opened == ["u1", "u2"] and fp.closed and core.client.sent["kind"] == "scan"
    assert pages[0]["html"].startswith("<template") and "captcha" in pages[1]["error"]


def test_api_leases_scan_to_the_browser_worker_and_ingests_the_result(setup, app_cfg, clock):  # noqa: F811
    from jobpipe.api.worker import WorkerAPI
    from jobpipe.config.settings import Secrets

    conn, notifier, make = setup
    make("hh")
    app_cfg.secrets = Secrets({"WORKER_TOKEN": "t"})
    Queue(conn, clock, app_cfg.settings.queue).enqueue(
        WEB_SCAN, {"source": "hh", "platform": "hh", "urls": ["u"]}, idempotency_key="k")
    api = WorkerAPI(app_cfg, clock, notifier=notifier)
    task = api.lease_once("laptop")
    assert task["type"] == WEB_SCAN
    out = api.result({"task_id": task["task_id"], "kind": "scan", "app_id": "scan:hh",
                      "result": {"source": "hh", "pages": [{"url": "https://hh.kz/s", "html": page()}]}}, None)
    assert out["outcome"] == "ok" and conn.execute("SELECT count(*) FROM jobs WHERE source='hh'").fetchone()[0] == 2
    assert api.lease_once("laptop") is None


def test_browser_that_cannot_start_is_reported_not_lost():
    core = FakeCore()

    def boom(platform):
        raise RuntimeError("profile in use")

    w = Worker(WorkerCfg(core_url="http://x", token="t"), {}, core, boom, sleep=lambda s: None)
    w.handle({"task_id": 8, "type": WEB_SCAN, "source": "hh", "platform": "hh", "urls": ["u1"]})
    assert "browser did not start" in core.client.sent["result"]["pages"][0]["error"]


def test_scan_tasks_are_not_taken_by_the_vm_runner():
    from jobpipe.workers.handlers import HANDLERS

    assert WEB_SCAN not in HANDLERS


def test_queue_payload_roundtrip(app_cfg, clock):
    from jobpipe.adapters.storage.db import open_db

    conn = open_db(app_cfg.paths.db_path, clock)
    q = Queue(conn, clock, app_cfg.settings.queue)
    q.enqueue(WEB_SCAN, {"source": "hh", "platform": "hh", "urls": ["u"]}, idempotency_key="k")
    t = q.lease("worker:laptop", [WEB_SCAN])
    assert t.payload["urls"] == ["u"]
