import httpx
import pytest

from jobpipe.adapters.http import Blocked, FetchError, Http


def make(handler, **kw):
    sleeps = []
    clock = {"t": 0.0}
    http = Http(
        httpx.Client(transport=httpx.MockTransport(handler)), sleep=sleeps.append, monotonic=lambda: clock["t"], **kw
    )
    return http, sleeps


def robots(body, status=200):
    return httpx.Response(status, text=body)


def test_robots_disallow_blocks_and_is_cached():
    calls = []

    def h(req):
        calls.append(req.url.path)
        if req.url.path == "/robots.txt":
            return robots("User-agent: *\nDisallow: /private/\n")
        return httpx.Response(200, json={"ok": True})

    http, _ = make(h)
    assert http.get_json("https://x.test/public") == {"ok": True}
    with pytest.raises(Blocked, match="robots"):
        http.get_json("https://x.test/private/a")
    assert calls.count("/robots.txt") == 1


@pytest.mark.parametrize("status,allowed", [(404, True), (401, True), (503, False)])
def test_robots_status_rules(status, allowed):
    def h(req):
        if req.url.path == "/robots.txt":
            return robots("", status)
        return httpx.Response(200, json={})

    http, _ = make(h)
    if allowed:
        assert http.get_json("https://x.test/a") == {}
    else:
        with pytest.raises(Blocked):
            http.get_json("https://x.test/a")


@pytest.mark.parametrize("status", [401, 403, 429])
def test_refusals_are_blocked_not_retried(status):
    calls = []

    def h(req):
        if req.url.path == "/robots.txt":
            return robots("", 404)
        calls.append(1)
        return httpx.Response(status)

    http, _ = make(h)
    with pytest.raises(Blocked):
        http.get_text("https://x.test/a")
    assert len(calls) == 1


def test_server_errors_retry_then_fail():
    calls = []

    def h(req):
        if req.url.path == "/robots.txt":
            return robots("", 404)
        calls.append(1)
        return httpx.Response(502)

    http, _ = make(h, retries=2)
    with pytest.raises(FetchError, match="502"):
        http.get_text("https://x.test/a")
    assert len(calls) == 3


def test_captcha_page_is_blocked():
    def h(req):
        if req.url.path == "/robots.txt":
            return robots("", 404)
        return httpx.Response(200, text='<div class="g-recaptcha"></div>', headers={"content-type": "text/html"})

    http, _ = make(h)
    with pytest.raises(Blocked, match="captcha"):
        http.get_text("https://x.test/a")


def test_per_host_pacing():
    def h(req):
        if req.url.path == "/robots.txt":
            return robots("", 404)
        return httpx.Response(200, text="ok")

    http, sleeps = make(h, min_interval_s=1.0)
    http.get_text("https://x.test/a")
    http.get_text("https://x.test/b")
    assert sleeps and all(0 < s <= 1.0 for s in sleeps)


def test_a_slow_host_gets_its_own_interval():
    import httpx

    from jobpipe.adapters.http import Http

    clock = {"t": 0.0}
    slept = []
    h = Http(httpx.Client(transport=httpx.MockTransport(lambda r: httpx.Response(200, json={}))),
             min_interval_s=1.0, host_intervals={"slow.example": 3.0}, respect_robots=False,
             sleep=lambda s: (slept.append(s), clock.__setitem__("t", clock["t"] + s)),
             monotonic=lambda: clock["t"])
    h.get_json("https://slow.example/a")
    h.get_json("https://slow.example/b")
    h.get_json("https://fast.example/a")
    h.get_json("https://fast.example/b")
    assert slept == [3.0, 1.0]


def test_arbeitnow_collects_its_visa_sponsorship_listing():
    import httpx

    from jobpipe.adapters.http import Http
    from jobpipe.adapters.sources.aggregators import Arbeitnow
    from jobpipe.adapters.sources.base import SourceContext

    def job(slug):
        return {"slug": slug, "company_name": "Acme", "title": "C++ Engineer", "url": f"https://x/{slug}",
                "description": "<p>Build things.</p>", "location": "Berlin", "remote": False,
                "created_at": 1796000000, "tags": []}

    def handle(req):
        if req.url.path == "/visa-sponsorship-jobs":
            if req.url.params.get("page") == "1":
                return httpx.Response(200, text='<a href="https://www.arbeitnow.com/jobs/companies/acme/old-1">'
                                                 '</a><a href="https://www.arbeitnow.com/jobs/companies/acme/new-2"></a>')
            return httpx.Response(200, text="<p>no jobs</p>")
        page = req.url.params.get("page")
        data = [job("new-2"), job("plain-3")] if page is None else [job("old-1")] if page == "2" else []
        return httpx.Response(200, json={"data": data})

    http = Http(httpx.Client(transport=httpx.MockTransport(handle)), respect_robots=False, sleep=lambda s: None)
    out = Arbeitnow().fetch(http, SourceContext())
    visa = {p.source_job_id for p in out.postings if p.extra.get("visa_sponsorship")}
    assert visa == {"new-2", "old-1"}
    assert {p.source_job_id for p in out.postings} == {"new-2", "plain-3", "old-1"}
    assert next(p for p in out.postings if p.source_job_id == "old-1").description.startswith("Visa sponsorship")
