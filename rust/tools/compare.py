"""Run `collect` in Python and in Rust on the same recorded answers and compare the two databases (ADR 0049, 0050).

    uv run python rust/tools/compare.py --rust rust/target/release/jobpipe-rs
    ... --recording DIR   answers of real sites (index.jsonl and one file per answer), not the committed fixtures
    ... --sources a,b     only these
    ... --bench           also peak memory and CPU time, on a database padded to --rows jobs

Both programs run as they do in production (the whole command, with their own config loading) in a temporary
JOBPIPE_HOME. A request to https://host/path goes to http://127.0.0.1:PORT/https/host/path: nothing reaches the
network, and nothing is read from or written to a real home. Three rounds share one database: an empty database, the
same answers again, then changed answers (jobs gone, jobs new, fields missing, answers that are broken).
Every table, the output, the messages to the owner and the requests must be equal; only times and process ids, and the
wording of a parser's error, are not compared. Linux only (memory comes from /proc).
"""
from __future__ import annotations

import argparse
import copy
import html
import http.server
import json
import os
import random
import re
import shutil
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import zlib
from collections.abc import Callable
from pathlib import Path
from typing import ClassVar, NamedTuple
from urllib.parse import parse_qsl, unquote, urlsplit

import yaml

REPO = Path(__file__).resolve().parents[2]
FIXTURES = REPO / "tests" / "fixtures" / "sources"
WHEN = {"created_at", "updated_at", "last_seen", "ts", "started_at", "finished_at", "applied_at", "next_run_at", "pid",
        "proc_start"}


class Answer(NamedTuple):
    status: int
    type: str = "application/json"
    body: bytes = b"{}"
    location: str | None = None
    retry_after: str | None = None


Site = Callable[[str, str, str], Answer]        # method, URL, body


# --- answers: the committed fixtures ------------------------------------------------------------

def edge_board() -> dict:
    """What real Greenhouse boards were seen to do, and what they could: made-up jobs."""
    job = {"title": "C++ Engineer", "location": {"name": "Amsterdam, Netherlands"}, "content": "&lt;p&gt;C++&lt;/p&gt;",
           "absolute_url": "https://example.com/0", "updated_at": "2026-11-25T10:09:55-05:00"}
    changes = [
        {}, {"title": "  C++\u00a0 Engineer \n"}, {"title": ""}, {"title": None}, {"absolute_url": ""},
        {"location": None},
        {"location": {"name": None}}, {"location": {"name": "Moscow, Russia"}}, {"content": None}, {"content": ""},
        {"content": "&lt;ul&gt;&lt;li&gt;5+ years of C++ experience&lt;/li&gt;&lt;li&gt;no visa &amp;amp; relocation"},
        {"content": "Salary: €90k - €120k. Visa sponsorship is available. Remote. " * 200},
        {"title": "Инженер-программист", "content": "&lt;p&gt;Опыт от 2 лет, удалённо, поможем с визой&lt;/p&gt;"},
        {"title": "Backend Developer 🛡 \"quoted\" \\ \u2028", "content": "tab\there\u0001 \u001f and \u0085 end 😀"},
        {"first_published": "2026-11-20T00:00:00Z"}, {"first_published": "soon"}, {"updated_at": None},
        {"title": "Software Engineer", "content": "Must be a US citizen."}, {"title": "Sales Engineer"},
        {"title": "Quant Developer", "content": "at least seven years of experience"},
        {"location": ""}, {"id": "x"}, {"id": None},
        {"metadata": [{"content": "not this one", "id": 5}], "departments": [{"id": 1, "jobs": [{"id": 77}]}]},
    ]
    jobs = [{"id": 100 + i, **job, "absolute_url": f"https://example.com/{i}", **c} for i, c in enumerate(changes)]
    return {"meta": {"total": len(jobs)}, "jobs": [*jobs, jobs[0]]}


HOSTS = {"api.ashbyhq.com": "ashby_clickhouse.json", "api.lever.co": "lever_spotify.json",
         "himalayas.app": "himalayas.json", "jobicy.com": "jobicy.json", "weworkremotely.com": "wwr_backend.rss",
         "t.me": "tg_forcpp.html", "www.amazon.jobs": "amazon_nl.json", "career.habr.com": "habr_cpp.html",
         "api.hh.ru": "hh_vacancies.json", "apply.workable.com": "workable_huggingface.json"}
TYPES = {"html": "text/html; charset=utf-8", "rss": "application/rss+xml", "xml": "application/xml"}


def fixture(name: str) -> Answer:
    return Answer(200, TYPES.get(name.rsplit(".", 1)[1], "application/json"), (FIXTURES / name).read_bytes())


def fixtures(method: str, url: str, body: str) -> Answer:
    u = urlsplit(url)
    host, path, query = u.netloc, u.path, dict(parse_qsl(u.query))
    if path == "/robots.txt":
        return Answer(200, "text/plain", b"User-agent: *\nDisallow: /secret\n") if host == "t.me" else Answer(404)
    if host == "boards-api.greenhouse.io":
        token = path.split("/")[3]
        if token == "imc":
            return fixture("greenhouse_imc.json")
        if token in ("acme", "acme_inc", "acme_x"):
            return Answer(200, body=json.dumps(edge_board(), ensure_ascii=token == "acme").encode())
        if token == "sample":        # the himalayas listing below, on the company's own board
            j = json.loads(fixture("himalayas.json").body)["jobs"][0]
            job = {"id": 7, "title": j["title"].upper(), "content": html.escape(j["description"])}
            return Answer(200, body=json.dumps({"jobs": [{"id": "x7"}, job]}).encode())
        return Answer(200) if token == "empty" else Answer(404)
    if host in ("api.ashbyhq.com", "api.lever.co", "apply.workable.com") and not path.endswith("/fixture"):
        return Answer(404)
    if host == "himalayas.app":
        data = json.loads(fixture("himalayas.json").body)
        data["jobs"][0] |= {"companyName": "Sample", "applicationLink": "https://himalayas.app/companies/sample/jobs/x"}
        return Answer(200, body=json.dumps(data).encode())
    if host == "www.arbeitnow.com":
        jobs = json.loads(fixture("arbeitnow.json").body)["data"]
        page = int(query.get("page", 1))
        if path.endswith("/apply"):
            to = {"0": "https://jobs.lever.co/acme/1/apply?utm_source=a&lever-source=b%20c&ref=x", "1": "/elsewhere",
                  "2": "https://acme.example/careers"}.get(str(zlib.crc32(path.encode()) % 4))
            return Answer(302, location=to) if to else Answer(200, "text/html", b"a form")
        if path == "/visa-sponsorship-jobs":
            link = '<a href="https://www.arbeitnow.com/jobs/companies/acme/{}">x</a>'
            listed = [j["slug"] + ("" if page == 1 else "-2") for j in jobs[::3]] if page < 3 else []
            return Answer(200, "text/html", "".join(map(link.format, listed)).encode())
        if page > 3:
            jobs = []
        elif page > 1:
            jobs = [{**j, "slug": f"{j['slug']}-{page}", "url": f"{j['url']}-{page}"} for j in jobs]
        return Answer(200, body=json.dumps({"data": jobs}).encode())
    if host == "hn.algolia.com":
        return fixture("hn_stories.json" if "search_by_date" in path else "hn_comments_cpp.json")
    if host == "job.kaspi.kz":
        return fixture("careers_kaspi_sitemap.xml" if path.endswith(".xml") else "careers_kaspi_job.html")
    if host == "nvidia.wd5.myworkdayjobs.com":
        return fixture("workday_jobs.json" if method == "POST" and json.loads(body)["limit"] else "workday_job.json")
    return fixture(HOSTS[host]) if host in HOSTS else Answer(404)


FIXTURE_COMPANIES = [("IMC", "greenhouse", "imc"), ("Acme Inc", "greenhouse", "acme_inc"),
                     ("Acme", "greenhouse", "acme"), ("Acme X", "greenhouse", "acme_x"),
                     ("Empty", "greenhouse", "empty"), ("Gone", "greenhouse", "gone"),
                     ("Clickhouse", "ashby", "fixture"), ("Spotify", "lever", "fixture"),
                     ("Hugging Face", "workable", "fixture"), ("Nobody", "workable", "nobody")]
FIXTURE_PARAMS = {
    "amazon": {"countries": ["NLD", "DEU"], "max_pages": 2},
    "telegram": {"channels": ["forcpp"]},
    "careers": {"sites": [{"key": "kaspi", "company": "Kaspi.kz", "max_new": 5, "include": "vacanc|job",
                           "sitemap": "https://job.kaspi.kz/sitemap/vacancies.xml"}]},
    "hh": {"contact": "jobpipe-test/0.1 (owner)", "areas": ["kz", "ru"], "queries": ["c++"], "max_pages": 2,
           "period_days": 7},
}


# --- answers: a recording --------------------------------------------------------------------------

def canonical(method: str, url: str, body: str) -> tuple:
    """The two clients may escape the same address differently."""
    u = urlsplit(url)
    return method, u.scheme, u.netloc, unquote(u.path), tuple(parse_qsl(u.query)), body and json.dumps(
        json.loads(body), sort_keys=True)


def recording(folder: Path) -> Site:
    answers: dict[tuple, Answer] = {}
    pages: dict[str, list[Answer]] = {}
    for line in (folder / "index.jsonl").read_text(encoding="utf-8").splitlines():
        r = json.loads(line)
        a = Answer(r["status"], r["type"], (folder / r["file"]).read_bytes(), r["location"])
        answers[canonical(r["method"], r["url"], r["body"])] = a
        if a.status == 200 and b"JobPosting" in a.body:
            pages.setdefault(urlsplit(r["url"]).netloc, []).append(a)

    def site(method: str, url: str, body: str) -> Answer:
        a = answers.get(canonical(method, url, body))
        if a is None and (known := pages.get(urlsplit(url).netloc)):
            # a career site's page that a later round asks for: another page of that site stands in
            a = known[zlib.crc32(url.encode()) % len(known)]
        return a or Answer(404)
    return site


# --- changed answers ---------------------------------------------------------------------------------

IDS = ("id", "slug", "guid", "shortcode", "objectID", "id_icims")
TITLES = ("title", "jobTitle", "text", "name")


def places(node, path=()) -> list[tuple]:
    """Every field of a job, as a path."""
    out = []
    for k, v in node.items() if isinstance(node, dict) else enumerate(node) if isinstance(node, list) else ():
        out += [(*path, k), *places(v, (*path, k))]
    return out


def spoil(job: dict, rnd: random.Random) -> dict:
    """The job without one of its fields, or with an empty one: what a site may do any day."""
    job = copy.deepcopy(job)
    path = rnd.choice(places(job))
    node = job
    for k in path[:-1]:
        node = node[k]
    how = rnd.choice(["gone", None, ""])
    if how == "gone" and isinstance(node, dict):
        del node[path[-1]]
    elif not isinstance(node[path[-1]], dict | list) or (how is None and isinstance(node, dict)):
        node[path[-1]] = None if how == "gone" else how
    return job


def change_jobs(jobs: list, every: int, fields: bool, rnd: random.Random) -> list:
    fresh = []
    for j in jobs[::every]:
        j = {**j}
        for k in IDS:
            if j.get(k):
                j[k] = j[k] + 10**12 if isinstance(j[k], int) else f"{j[k]}9"
        for k in TITLES:
            if isinstance(j.get(k), str):
                j[k] += " II"
        fresh.append(j)
    if fields:
        fresh += [spoil(j, rnd) for j in fresh for _ in range(3)]
    return [j for i, j in enumerate(jobs) if i % every] + fresh


def changed(site: Site, every: int, broken: bool) -> Site:
    """The next day: every n-th job is gone and as many are new; `broken`: also fields and whole answers."""
    done: dict[tuple, Answer] = {}

    def make(method: str, url: str, body: str) -> Answer:
        a = site(method, url, body)
        key = zlib.crc32(repr(canonical(method, url, body)).encode())
        rnd = random.Random(key)
        if a.status != 200 or url.endswith("/robots.txt"):
            return a
        if broken and key % 23 == 0:
            return rnd.choice([Answer(404), Answer(200, "text/html", b"<html>busy</html>"), Answer(403),
                               a._replace(body=a.body[:len(a.body) // 2])])
        text = a.body.decode("utf-8", "replace")
        if "json" in a.type:
            data = json.loads(text)
            if isinstance(data, list):
                data = change_jobs(data, every, broken, rnd)
            for k, v in data.items() if isinstance(data, dict) else ():
                if isinstance(v, list) and v and isinstance(v[0], dict):
                    data[k] = change_jobs(v, every, broken, rnd)
            return a._replace(body=json.dumps(data, ensure_ascii=False).encode())

        def state(m: re.Match) -> str:           # JSON inside a page: Habr's list, a JobPosting
            try:
                data = json.loads(m[2])
            except ValueError:
                return m[0]
            if isinstance(data, dict) and "vacancies" in data:
                data["vacancies"]["list"] = change_jobs(data["vacancies"]["list"], every, broken, rnd)
            elif isinstance(data, dict) and broken:
                data = spoil(data, rnd)
            return m[1] + json.dumps(data, ensure_ascii=False) + m[3]

        text = re.sub(r"(?s)(<script[^>]*json[^>]*>)(.*?)(</script>)", state, text)
        n = iter(range(10**9))
        text = re.sub(r"(?s)<item>.*?</item>|<url>.*?</url>", lambda m: m[0] if next(n) % every else "", text)
        text = re.sub(r'(data-post="\w+/)(\d+)', lambda m: f"{m[1]}{int(m[2]) + int(m[2]) % 2 * 10**6}", text)
        return a._replace(body=text.encode())

    def cached(method: str, url: str, body: str) -> Answer:
        key = canonical(method, url, body)
        if key not in done:
            done[key] = make(method, url, body)
        return done[key]
    return cached


class Web(http.server.BaseHTTPRequestHandler):
    site: ClassVar[Site]
    asked: ClassVar[list[tuple]] = []
    told: ClassVar[list[str] | None] = None       # a list: Telegram is played here and its messages are kept in it
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        scheme, _, rest = self.path[1:].partition("/")
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0)).decode()
        request = (self.command, f"{scheme}://{rest}", body)
        if self.told is not None and rest.partition("/")[0] == "api.telegram.org":
            text = json.loads(body).get("text") if body.startswith("{") else body
            text = re.sub(r"^(📌 jobpipe · ).*", r"\1now", text or "")       # when it was drawn
            self.told.append(f"{rest.rpartition('/')[2]}: {wording(text)}")
            return self.answer(Answer(200, body=b'{"ok": true, "result": {"message_id": 1}}'))
        self.asked.append((*canonical(*request), self.headers.get("User-Agent"), self.headers.get("HH-User-Agent")))
        self.answer(type(self).site(*request))

    def answer(self, a: Answer) -> None:
        self.send_response(a.status)
        self.send_header("Content-Type", a.type)
        self.send_header("Content-Length", str(len(a.body)))
        if a.location:
            self.send_header("Location", a.location)
        if a.retry_after:
            self.send_header("Retry-After", a.retry_after)
        self.end_headers()
        self.wfile.write(a.body)

    do_POST = do_GET

    def log_message(self, *args):
        pass


class Server(http.server.ThreadingHTTPServer):
    def handle_error(self, request, client_address):
        """A client that ends with an open connection is not worth a traceback."""


# --- the two programs --------------------------------------------------------------------------

def python_child(base: str, home: str, ranged: bool, command: list[str]) -> int:
    import httpx

    from jobpipe import cli

    class Replay(httpx.HTTPTransport):
        def handle_request(self, request):
            u = request.url
            to = httpx.URL(f"{base}/{u.scheme}/{u.netloc.decode()}{u.raw_path.decode()}")
            return super().handle_request(httpx.Request(request.method, to, headers=request.headers,
                                                        content=request.read()))

    real = httpx.Client
    httpx.Client = httpx._api.Client = lambda **kw: real(**{**kw, "transport": Replay()})
    if ranged:      # what Python costs with a key range instead of substr() in _close_missing (PR 175)
        class Conn(sqlite3.Connection):
            def execute(self, sql, args=()):
                if sql == "SELECT id, state FROM jobs WHERE substr(id, 1, ?) = ?":
                    sql, args = "SELECT id, state FROM jobs WHERE id >= ? AND id < ?", (args[1], args[1][:-1] + ";")
                return super().execute(sql, args)

        plain = sqlite3.connect
        sqlite3.connect = lambda *a, **kw: plain(*a, factory=Conn, **kw)
    return cli.main(["--home", home, *command])


def command(which: str, rust: str, base: str, home: Path) -> list[str]:
    if which == "rust":
        return [rust, "run", "collect", "--replay", base]
    flag = ["--ranged"] if which == "python-range" else []
    return [sys.executable, str(Path(__file__).resolve()), "--child", base, "--home", str(home), *flag]


def same_hour(seconds: float) -> None:
    """Task keys hold the hour: when it ends within `seconds`, wait, so both versions run in the same one."""
    left = 3600 - time.time() % 3600
    if left < seconds:
        time.sleep(left + 0.1)


def run(cmd: list[str], home: Path, codes: tuple[int, ...] = (0,)) -> dict:
    """Wall and CPU seconds, peak resident memory in MB (VmHWM: the kernel's own high-water mark)."""
    env = {"PATH": os.environ["PATH"], "HOME": str(home), "JOBPIPE_HOME": str(home), "PYTHONUTF8": "1",
           "TZ": "UTC", "JOBPIPE_SECRETS": str(home / "test.env"), "JOBPIPE_PROMPTS": str(REPO / "prompts")}
    Web.asked.clear()
    if Web.told is not None:
        Web.told.clear()
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        t0 = time.monotonic()
        proc = subprocess.Popen(cmd, env=env, stdout=out, stderr=err)
        peak, done = 0, 0
        while not done:
            try:
                status = Path(f"/proc/{proc.pid}/status").read_text()
                if m := re.search(r"VmHWM:\s+(\d+)", status):
                    peak = max(peak, int(m[1]))
            except OSError:
                pass
            time.sleep(0.002)
            done, code, usage = os.wait4(proc.pid, os.WNOHANG)
        wall = time.monotonic() - t0
        proc.returncode = os.waitstatus_to_exitcode(code)
        out.seek(0)
        err.seek(0)
        if proc.returncode not in codes:
            raise SystemExit(f"{cmd[0]} failed ({proc.returncode}):\n{err.read().decode()[-3000:]}")
        said = err.read().decode()
        return {"code": proc.returncode, "mb": peak / 1024, "cpu": usage.ru_utime + usage.ru_stime, "wall": wall,
                "out": wording(out.read().decode()), "told": list(Web.told or []),
                "requests": list(Web.asked), "err": said}


# --- comparing -----------------------------------------------------------------------------------

def wording(text: str) -> str:
    """A unit that failed on an unexpected answer: that it failed is compared, not how the parser put it."""
    return re.sub(r'\w{0,60}Error: [^\n"]*', "parser error", text)


def tables(db: Path) -> dict[str, list[dict]]:
    conn = sqlite3.connect(db)
    conn.row_factory = sqlite3.Row
    names = [r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")]
    out = {}
    for name in names:
        rows = [dict(r) for r in conn.execute(f'SELECT * FROM "{name}"')]
        if name == "source_cursors":                # which key was written first means nothing
            rows.sort(key=lambda r: (r["source"], r["key"]))
        for r in rows:
            for k in WHEN & r.keys():
                r[k] = None if r[k] is None else "set"
            if name == "control_flags" or name == "control":
                r["value"] = "set" if str(r.get("key", "")).startswith("last_run") else r.get("value")
            if name == "runs":                     # an object: its order means nothing
                r["info_json"] = json.loads(r["info_json"] or "null")
            if name == "source_runs" and r["error"]:
                r["error"] = wording(r["error"])
        out[name] = rows
    conn.close()
    return out


def compare(a: Path, b: Path, label: str) -> int:
    left, right = tables(a), tables(b)
    bad = 0
    for name in sorted(left.keys() | right.keys()):
        x, y = left.get(name), right.get(name)
        if x == y:
            continue
        bad += 1
        print(f"  DIFFERENT {name}: python {len(x or [])} rows, rust {len(y or [])}")
        shown = [(p, q) for p, q in zip(x or [], y or [], strict=False) if p != q][:3]
        for p, q in shown:
            for k in p:
                if p[k] != q.get(k):
                    v, w = str(p[k]), str(q.get(k))
                    at = max(0, next((i for i, (c, d) in enumerate(zip(v, w, strict=False)) if c != d), 0) - 60)
                    print(f"    {p.get('id') or p.get('source')} {k} from character {at}")
                    print(f"      python {v[at:at + 300]!r}\n      rust   {w[at:at + 300]!r}")
    count = {k: len(v) for k, v in left.items() if v}
    print(f"{'EQUAL' if not bad else 'NOT EQUAL'}  {label}: {count}", flush=True)
    return bad


def edit(path: Path, change: Callable[[dict], None]) -> None:
    data = yaml.safe_load(path.read_text(encoding="utf-8"))
    change(data)
    path.write_text(yaml.safe_dump(data, allow_unicode=True, sort_keys=False), encoding="utf-8")


def make_home(root: Path, args, engine: str, open_filters: bool) -> Path:
    from jobpipe.adapters.storage.db import open_db

    root.mkdir()
    conf = root / "config"
    shutil.copytree(REPO / "config.example", conf)

    def sources(data: dict) -> None:
        data["http"] |= {"min_interval_s": 0, "host_intervals": {}}       # the pauses are not what is measured
        for name, s in data["sources"].items():
            s["engine"] = engine
            if not args.recording:
                s["enabled"] = True
                s["params"] = {**s.get("params", {}), **FIXTURE_PARAMS.get(name, {})}
            if args.sources:
                s["enabled"] = name in args.sources.split(",")

    edit(conf / "sources.yaml", sources)
    edit(conf / "settings.yaml", lambda d: d.update(telegram={**(d.get("telegram") or {}), "owner_id": 1}))
    (root / "test.env").write_text("TELEGRAM_BOT_TOKEN=1:made-up\n", encoding="utf-8")
    if not args.recording:
        rows = [{"name": n, "ats": a, "token": t} for n, a, t in FIXTURE_COMPANIES]
        edit(conf / "companies.yaml", lambda d: d.update(companies=rows))
    if open_filters:
        edit(conf / "filters.yaml", lambda d: d.update(title_include=["re:."], title_exclude=[], text_exclude=[],
                                                       max_required_years=None))
    (root / "data").mkdir()
    open_db(db_of(root)).close()
    return root


def db_of(home: Path) -> Path:
    return home / "data" / "jobpipe.db"


def checkpoint(db: Path) -> None:
    conn = sqlite3.connect(db)
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    conn.close()


def pad(db: Path, rows: int) -> int:
    """More jobs, so that the table is as long as in production."""
    conn = sqlite3.connect(db)
    have = conn.execute("SELECT COUNT(*) FROM jobs").fetchone()[0]
    text = json.dumps({"description": "Made-up text about a job. " * 150})
    conn.executemany(
        "INSERT INTO jobs(id, state, data_json, created_at, updated_at, source, kind, company, title, fingerprint) "
        "VALUES (?, 'dropped', ?, '2026-11-01T00:00:00Z', '2026-11-01T00:00:00Z', 'other', 'aggregator', 'X', 'Y', ?)",
        ((f"other:{i}", text, f"x{i}|y|z") for i in range(max(0, rows - have))))
    conn.commit()
    total = conn.execute("SELECT COUNT(*) FROM jobs").fetchone()[0]
    conn.close()
    checkpoint(db)
    return total


# --- main ---------------------------------------------------------------------------------------

def parity(args, base: str, site: Site, work: Path) -> int:
    Web.told = []
    rounds = [("empty database", site), ("same answers again", site), ("changed answers", changed(site, 7, True))]
    bad = 0
    for kind in args.filters.split(","):
        homes = {w: make_home(work / f"{w}-{kind}", args, w, kind == "open") for w in ("python", "rust")}
        for i, (label, now) in enumerate(rounds):
            Web.site = staticmethod(now)
            if i and not args.recording:          # from now on the laptop worker reads hh
                for h in homes.values():
                    edit(h / "config" / "sources.yaml", lambda d: d["sources"]["hh"]["params"].update(via="worker"))
            same_hour(30)
            got = {w: run(command(w, args.rust, base, h), h) for w, h in homes.items()}
            p, r = got["python"], got["rust"]
            for what in ("out", "told", "requests"):
                if p[what] != r[what]:
                    bad += 1
                    x, y = (v if isinstance(v, list) else v.splitlines() for v in (p[what], r[what]))
                    print(f"  DIFFERENT {what}: python {len(x)}, rust {len(y)}")
                    for one, two in [(a, b) for a, b in zip(x, y, strict=False) if a != b][:3]:
                        print(f"    python {one}\n    rust   {two}")
            print(r["out"].rstrip())
            print(f"({len(r['requests'])} requests, {len(r['told'])} messages to the owner; CPU s and peak MB: "
                  f"python {p['cpu']:.1f}, {p['mb']:.0f}; rust {r['cpu']:.1f}, {r['mb']:.0f})", flush=True)
            bad += compare(db_of(homes["python"]), db_of(homes["rust"]), f"{kind} filters, {label}")
    return bad


def bench(args, base: str, site: Site, work: Path) -> None:
    start = {w: make_home(work / f"start-{w}", args, w, False) for w in ("python", "rust")}
    full = make_home(work / "full", args, "rust", False)
    Web.site = staticmethod(site)
    run(command("rust", args.rust, base, full), full)
    total = pad(db_of(full), args.rows)
    print(f"\nusual run: {total} jobs stored, 1 of 50 listed jobs new")
    print(f"{'':14}{'':14}{'peak MB':>9}{'CPU s':>8}{'wall s':>8}   (usual run: median of {args.repeat})")
    # the first run is minutes long in Python and happens once in a database's life: measured once
    for label, db, now, ways, repeat in (
            ("usual run", db_of(full), changed(site, 50, False), ("python", "python-range", "rust"), args.repeat),
            ("first run", None, site, ("python", "rust"), 1)):
        Web.site = staticmethod(now)
        for w in ways:
            got = []
            for i in range(repeat):
                home = work / f"run-{label[:5]}-{w}-{i}"
                shutil.copytree(start["rust" if w == "rust" else "python"], home)
                if db:
                    shutil.copy(db, db_of(home))
                got.append(run(command(w, args.rust, base, home), home))
                shutil.rmtree(home)
            med = {k: statistics.median(g[k] for g in got) for k in ("mb", "cpu", "wall")}
            print(f"{label:14}{w:14}{med['mb']:9.1f}{med['cpu']:8.2f}{med['wall']:8.2f}", flush=True)
    print(f"rust binary: {Path(args.rust).stat().st_size / 1e6:.1f} MB")


def main() -> int:
    ap = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    ap.add_argument("--rust", default=str(REPO / "rust" / "target" / "release" / "jobpipe-rs"))
    ap.add_argument("--recording", type=Path)
    ap.add_argument("--sources")
    ap.add_argument("--bench", action="store_true")
    ap.add_argument("--filters", default="example,open", help="open: every job goes through all the signals")
    ap.add_argument("--no-parity", action="store_true")
    ap.add_argument("--rows", type=int, default=52000)
    ap.add_argument("--repeat", type=int, default=3)
    ap.add_argument("--child", help=argparse.SUPPRESS)
    ap.add_argument("--home", help=argparse.SUPPRESS)
    ap.add_argument("--ranged", action="store_true", help=argparse.SUPPRESS)
    args = ap.parse_args()
    if args.child:
        return python_child(args.child, args.home, args.ranged, ["run", "collect"])

    args.rust = str(Path(args.rust).resolve())
    site = recording(args.recording) if args.recording else fixtures
    server = Server(("127.0.0.1", 0), Web)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{server.server_port}"
    bad = 0
    with tempfile.TemporaryDirectory(prefix="jobpipe-compare-") as tmp:
        if not args.no_parity:
            bad = parity(args, base, site, Path(tmp))
        if args.bench:
            bench(args, base, site, Path(tmp))
    server.shutdown()
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
