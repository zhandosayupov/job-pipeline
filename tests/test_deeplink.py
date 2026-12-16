"""Deep links for aggregators the worker cannot apply through (ADR 0042)."""

import json

import httpx
import yaml

from jobpipe.adapters.http import Http
from jobpipe.adapters.notifier.telegram import RecordingNotifier
from jobpipe.adapters.sources import FetchOutcome
from jobpipe.adapters.storage.db import open_db
from jobpipe.config.settings import CompaniesCfg, FiltersCfg, SourceCfg, SourcesCfg
from jobpipe.domain.job import Posting
from jobpipe.services import deeplink
from jobpipe.services.collect import Collector

from .conftest import REPO

TEXT = ("We build high performance C++ services for market data: networking, latency, profiling, concurrency, "
        "distributed systems, observability, deployment pipelines, incident response, design reviews, mentoring, "
        "documentation, testing frameworks, memory allocators, kernel bypass, protocols, serialization, storage "
        "engines, monitoring dashboards, capacity planning and release engineering across several regions.")
OTHER = ("Our marketing agency seeks a creative designer who loves colorful brand campaigns, social media "
         "calendars, influencer outreach, photography briefs, copywriting, customer personas, event booths, "
         "printed brochures, newsletter layouts and cheerful presentations for retail clients worldwide.")


def http(boards: dict, seen: list | None = None) -> Http:
    def handler(req: httpx.Request):
        if req.url.path == "/robots.txt":
            return httpx.Response(404)
        if seen is not None:
            seen.append(f"{req.url.host}{req.url.path}")
        body = boards.get(f"{req.url.host}{req.url.path}")
        if isinstance(body, int):
            return httpx.Response(body)
        return httpx.Response(200, json=body) if body is not None else httpx.Response(404)

    return Http(httpx.Client(transport=httpx.MockTransport(handler)), sleep=lambda s: None, retries=0)


ASHBY = {"jobs": [{"title": "Senior C++ Engineer", "descriptionPlain": TEXT,
                   "applyUrl": "https://jobs.ashbyhq.com/acme/1/application"}]}


def test_board_names_come_from_the_listing_and_the_company():
    url = "https://himalayas.app/companies/open-cx/jobs/x?utm_source=api"
    assert deeplink.board_slugs("Open CX", url) == ["open-cx", "opencx"]
    assert deeplink.board_slugs("EnCharge AI", "https://jobicy.com/jobs/1-x") == ["enchargeai", "encharge-ai"]
    assert deeplink.board_slugs("Аrctic7", "https://jobicy.com/jobs/2-y") == []      # not a board name


def test_the_same_title_and_the_same_words_is_the_same_job():
    jobs = [("Senior C++ Engineer", "https://a/namesake", OTHER), ("Senior C++ Engineer", "https://a/ours", TEXT)]
    assert deeplink.pick("senior c++ engineer", TEXT, jobs) == "https://a/ours"
    assert deeplink.pick("Senior C++ Engineer", TEXT, jobs[:1]) is None             # a namesake's job
    assert deeplink.pick("Staff C++ Engineer", TEXT, jobs) is None                   # another title
    assert deeplink.pick("Senior C++ Engineer", "short teaser", jobs) is None        # nothing to compare


def test_find_asks_each_board_once_and_leaves_a_refusing_host_alone():
    seen: list = []
    boards = {"boards-api.greenhouse.io/v1/boards/acme/jobs": 429,
              "api.ashbyhq.com/posting-api/job-board/acme": ASHBY}
    cache: dict = {}
    web = http(boards, seen)
    for _ in range(2):
        url = deeplink.find(web, "Acme", "Senior C++ Engineer", TEXT, "https://jobicy.com/jobs/1-x", cache)
        assert url == "https://jobs.ashbyhq.com/acme/1/application"
    assert seen == ["boards-api.greenhouse.io/v1/boards/acme/jobs", "api.lever.co/v0/postings/acme",
                    "api.ashbyhq.com/posting-api/job-board/acme"]


def test_greenhouse_jobs_open_on_the_embed_form():
    board = {"jobs": [{"id": 77, "title": "Senior C++ Engineer",
                       "content": "&lt;p&gt;" + TEXT + "&lt;/p&gt;"}]}
    web = http({"boards-api.greenhouse.io/v1/boards/acme/jobs": board})
    assert deeplink.find(web, "Acme", "Senior C++ Engineer", TEXT, "", {}) == (
        "https://job-boards.greenhouse.io/embed/job_app?for=acme&token=77")


class Script:
    def __init__(self, postings):
        self.postings = postings

    def fetch(self, http, ctx):
        return FetchOutcome(postings=self.postings)


def test_collect_replaces_an_aggregator_link_and_drops_the_second_copy(app_cfg, clock):
    app_cfg.filters = FiltersCfg.model_validate(
        yaml.safe_load((REPO / "config.example" / "filters.yaml").read_text(encoding="utf-8")))
    app_cfg.companies = CompaniesCfg()
    app_cfg.sources = SourcesCfg(sources={n: SourceCfg(enabled=True) for n in ("himalayas", "jobicy")})
    conn = open_db(app_cfg.paths.db_path, clock)

    def posting(source, url, company="Acme"):
        return Posting(source=source, kind="aggregator", source_job_id="1", company=company,
                       title="Senior C++ Engineer", url=url, description=TEXT, location="Worldwide")

    listing = "https://himalayas.app/companies/acme/jobs/senior-cpp-engineer"
    registry = {"himalayas": lambda: Script([posting("himalayas", listing)]),
                "jobicy": lambda: Script([posting("jobicy", "https://jobicy.com/jobs/1-x", "Acme Inc.")])}
    web = http({"api.ashbyhq.com/posting-api/job-board/acme": ASHBY})
    Collector(conn, clock, app_cfg, web, RecordingNotifier(), registry=registry).run()

    rows = {r["id"]: r for r in conn.execute("SELECT id, url, state, drop_rule, data_json FROM jobs")}
    assert rows["himalayas:1"]["url"] == "https://jobs.ashbyhq.com/acme/1/application"
    assert json.loads(rows["himalayas:1"]["data_json"])["listing_url"] == listing
    assert (rows["jobicy:1"]["state"], rows["jobicy:1"]["drop_rule"]) == ("dropped", "duplicate")


def test_arbeitnow_apply_redirect_gives_the_employers_form():
    import httpx

    from jobpipe.adapters.http import Http

    targets = {"a": "https://jobs.lever.co/acme/1/apply?utm_source=arbeitnow.fr&lever-source=x",
               "b": "https://careers.acme.example/jobs/2", "c": None}
    seen = []

    def handler(request):
        seen.append(str(request.url))
        if request.url.path == "/robots.txt":
            return httpx.Response(404)
        key = request.url.path.split("/")[-2]
        if key == "d":
            return httpx.Response(429)
        return httpx.Response(302, headers={"location": targets[key]}) if targets[key] else httpx.Response(200)

    http = Http(httpx.Client(transport=httpx.MockTransport(handler), follow_redirects=True), sleep=lambda s: None)
    base, cache = "https://www.arbeitnow.fr/jobs/companies/acme/", {}
    assert deeplink.employer_link(http, base + "a", cache) == "https://jobs.lever.co/acme/1/apply?lever-source=x"
    assert deeplink.employer_link(http, base + "b", cache) is None         # not a form the worker knows
    assert deeplink.employer_link(http, base + "c", cache) is None         # filled on arbeitnow itself
    assert not any("lever.co" in u or "acme.example" in u for u in seen)   # the redirect is read, not followed
    assert deeplink.employer_link(http, "https://jobicy.com/jobs/1", cache) is None
    assert deeplink.employer_link(http, base + "d", cache) is None
    n = len(seen)
    assert deeplink.employer_link(http, base + "a", cache) is None         # refused once: not asked again
    assert len(seen) == n
