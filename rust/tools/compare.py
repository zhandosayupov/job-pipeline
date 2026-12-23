"""Run `collect` for Greenhouse in Python and in Rust on the same boards and compare the two databases (ADR 0049).

    uv run python rust/tools/compare.py --rust rust/target/release/jobpipe-rs
    ... --boards DIR      recorded boards, one <token>.json each, instead of the committed fixture
    ... --bench           also peak memory and CPU time, on a database padded to --rows jobs

Both programs run as they do in production (the whole command, with their own config loading), against a server on
127.0.0.1 and a temporary JOBPIPE_HOME. Nothing is read from or written to a real one. Three rounds share one
database: an empty database, the same boards again, then changed boards (jobs gone, new, a board that fails).
Every table, the output and the messages to the owner must be equal; only times and process ids are not compared.
Linux only (memory comes from /proc).
"""
from __future__ import annotations

import argparse
import http.server
import json
import os
import re
import shutil
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import ClassVar

import yaml

REPO = Path(__file__).resolve().parents[2]
FIXTURE = REPO / "tests" / "fixtures" / "sources" / "greenhouse_imc.json"
WHEN = {"created_at", "updated_at", "last_seen", "ts", "started_at", "finished_at", "applied_at", "pid", "proc_start"}


# --- boards ----------------------------------------------------------------------------------

def edge_board() -> dict:
    """What real boards were seen to do, and what they could: made-up jobs."""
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
        {"metadata": [{"content": "not this one", "id": 5}], "departments": [{"id": 1, "jobs": [{"id": 77}]}]},
    ]
    jobs = [{"id": 100 + i, **job, "absolute_url": f"https://example.com/{i}", **c} for i, c in enumerate(changes)]
    return {"meta": {"total": len(jobs)}, "jobs": [*jobs, jobs[0]]}


def load_boards(folder: Path | None) -> dict[str, bytes]:
    if folder:
        return {p.stem: p.read_bytes() for p in sorted(folder.glob("*.json"))}
    board = edge_board()
    return {"imc": FIXTURE.read_bytes(), "acme_inc": json.dumps(board).encode(), "acme": json.dumps(board).encode(),
            "acme_x": json.dumps(board, ensure_ascii=False).encode(), "empty": b'{"jobs": []}'}


def changed(boards: dict[str, bytes], every: int, broken: bool) -> dict[str, bytes | int]:
    """The next day: every n-th job is gone and as many are new."""
    out: dict[str, bytes | int] = {}
    for token, body in boards.items():
        data = json.loads(body)
        jobs, fresh = data.get("jobs", []), []
        for j in jobs[::every]:
            fresh.append({**j, "id": j["id"] + 10**12, "title": f"{j.get('title') or ''} II"})
        data["jobs"] = [j for i, j in enumerate(jobs) if i % every] + fresh
        out[token] = json.dumps(data, ensure_ascii=False).encode()
    if broken:
        answers = [404, b"<html>busy</html>", b'{"jobs": [{"id": 1, "title": "Eng']
        out |= dict(zip(sorted(out)[-3:], answers, strict=True))
    return out


class Boards(http.server.BaseHTTPRequestHandler):
    now: ClassVar[dict[str, bytes | int]] = {}
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        m = re.fullmatch(r"/v1/boards/([^/]+)/jobs\?content=true", self.path)
        body = self.now.get(m[1], 404) if m else 404
        status, body = (body, b"{}") if isinstance(body, int) else (200, body)
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


# --- the two programs --------------------------------------------------------------------------

class Server(http.server.ThreadingHTTPServer):
    def handle_error(self, request, client_address):
        """A client that ends with an open connection is not worth a traceback."""


def python_child(base: str, home: str, ranged: bool) -> int:
    from jobpipe import cli
    from jobpipe.adapters.sources.ats import Greenhouse

    Greenhouse.base = base + "/v1/boards/{token}/jobs"
    if ranged:      # what Python would cost with a key range instead of substr() in _close_missing
        class Conn(sqlite3.Connection):
            def execute(self, sql, args=()):
                if sql == "SELECT id, state FROM jobs WHERE substr(id, 1, ?) = ?":
                    sql, args = "SELECT id, state FROM jobs WHERE id >= ? AND id < ?", (args[1], args[1][:-1] + ";")
                return super().execute(sql, args)

        plain = sqlite3.connect
        sqlite3.connect = lambda *a, **kw: plain(*a, factory=Conn, **kw)
    return cli.main(["--home", home, "run", "collect", "--sources", "greenhouse"])


def command(which: str, rust: str, base: str, home: Path) -> list[str]:
    if which == "rust":
        return [rust, "run", "collect", "--sources", "greenhouse", "--base-url", base]
    flag = ["--ranged"] if which == "python-range" else []
    return [sys.executable, str(Path(__file__).resolve()), "--child", base, "--home", str(home), *flag]


def run(cmd: list[str], home: Path) -> dict:
    """Wall and CPU seconds, peak resident memory in MB (VmHWM: the kernel's own high-water mark)."""
    env = {"PATH": os.environ["PATH"], "HOME": str(home), "JOBPIPE_HOME": str(home), "PYTHONUTF8": "1",
           "TZ": "UTC", "JOBPIPE_SECRETS": str(home / "none.env")}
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
        if proc.returncode:
            raise SystemExit(f"{cmd[0]} failed ({proc.returncode}):\n{err.read().decode()[-3000:]}")
        lines = [json.loads(x) for x in err.read().decode().splitlines() if x.startswith("{")]
        told = [x["data"]["text"] for x in lines if x.get("msg", "").startswith("notification")]
        return {"mb": peak / 1024, "cpu": usage.ru_utime + usage.ru_stime, "wall": wall, "out": out.read().decode(),
                "told": told}


# --- comparing -----------------------------------------------------------------------------------

def tables(db: Path) -> dict[str, list[dict]]:
    conn = sqlite3.connect(db)
    conn.row_factory = sqlite3.Row
    names = [r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")]
    out = {}
    for name in names:
        rows = [dict(r) for r in conn.execute(f'SELECT * FROM "{name}"')]
        for r in rows:
            for k in WHEN & r.keys():
                r[k] = None if r[k] is None else "set"
            if name == "control_flags" or name == "control":
                r["value"] = "set" if str(r.get("key", "")).startswith("last_run") else r.get("value")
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
                    print(f"    {p.get('id')} {k}")
                    print(f"      python {str(p[k])[:600]!r}\n      rust   {str(q.get(k))[:600]!r}")
    count = {k: len(v) for k, v in left.items() if v}
    print(f"{'EQUAL' if not bad else 'NOT EQUAL'}  {label}: {count}")
    return bad


def make_home(root: Path, boards: dict[str, bytes], open_filters: bool) -> Path:
    from jobpipe.adapters.storage.db import open_db

    root.mkdir()
    shutil.copytree(REPO / "config.example", root / "config")
    companies = [{"name": t.replace("_", " ").title(), "ats": "greenhouse", "token": t} for t in boards]
    (root / "config" / "companies.yaml").write_text(yaml.safe_dump({"companies": companies}), encoding="utf-8")
    sources = yaml.safe_load((root / "config" / "sources.yaml").read_text(encoding="utf-8"))
    sources["http"]["min_interval_s"] = 0          # the pause between boards is not what is measured
    (root / "config" / "sources.yaml").write_text(yaml.safe_dump(sources), encoding="utf-8")
    if open_filters:
        filters = yaml.safe_load((root / "config" / "filters.yaml").read_text(encoding="utf-8"))
        filters |= {"title_include": ["re:."], "title_exclude": [], "text_exclude": [], "max_required_years": None}
        (root / "config" / "filters.yaml").write_text(yaml.safe_dump(filters, allow_unicode=True), encoding="utf-8")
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
    """Other sources' jobs, so that the table is as long as in production."""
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

def parity(args, base: str, boards: dict[str, bytes], work: Path) -> int:
    rounds = [("empty database", boards), ("same boards again", boards), ("changed boards", changed(boards, 7, True))]
    bad = 0
    for kind in args.filters.split(","):
        homes = {w: make_home(work / f"{w}-{kind}", boards, kind == "open") for w in ("python", "rust")}
        for label, now in rounds:
            Boards.now = now
            got = {w: run(command(w, args.rust, base, h), h) for w, h in homes.items()}
            for what in ("out", "told"):
                if got["python"][what] != got["rust"][what]:
                    bad += 1
                    print(f"  DIFFERENT {what}\n    python {got['python'][what]}\n    rust   {got['rust'][what]}")
            print(f"{got['rust']['out'].rstrip()}  (messages to the owner: {len(got['rust']['told'])})")
            bad += compare(db_of(homes["python"]), db_of(homes["rust"]), f"{kind} filters, {label}")
    return bad


def bench(args, base: str, boards: dict[str, bytes], work: Path) -> None:
    start = make_home(work / "start", boards, False)
    full = make_home(work / "full", boards, False)
    Boards.now = boards
    run(command("rust", args.rust, base, full), full)
    total = pad(db_of(full), args.rows)
    size = sum(map(len, boards.values())) / 1e6
    print(f"\n{len(boards)} boards, {size:.0f} MB of JSON; usual run: {total} jobs stored, 1 of 50 listed jobs new")
    print(f"{'':14}{'':14}{'peak MB':>9}{'CPU s':>8}{'wall s':>8}   (usual run: median of {args.repeat})")
    # the first run is minutes long in Python and happens once in a database's life: measured once
    for label, template, now, ways, repeat in (
            ("usual run", full, changed(boards, 50, False), ("python", "python-range", "rust"), args.repeat),
            ("first run", start, boards, ("python", "rust"), 1)):
        Boards.now = now
        for w in ways:
            got = []
            for i in range(repeat):
                home = work / f"run-{label[:5]}-{w}-{i}"
                shutil.copytree(template, home)
                got.append(run(command(w, args.rust, base, home), home))
                shutil.rmtree(home)
            med = {k: statistics.median(g[k] for g in got) for k in ("mb", "cpu", "wall")}
            print(f"{label:14}{w:14}{med['mb']:9.1f}{med['cpu']:8.2f}{med['wall']:8.2f}", flush=True)
    print(f"rust binary: {Path(args.rust).stat().st_size / 1e6:.1f} MB")


def main() -> int:
    ap = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    ap.add_argument("--rust", default=str(REPO / "rust" / "target" / "release" / "jobpipe-rs"))
    ap.add_argument("--boards", type=Path)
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
        return python_child(args.child, args.home, args.ranged)

    args.rust = str(Path(args.rust).resolve())
    boards = load_boards(args.boards)
    server = Server(("127.0.0.1", 0), Boards)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{server.server_port}"
    bad = 0
    with tempfile.TemporaryDirectory(prefix="jobpipe-compare-") as tmp:
        if not args.no_parity:
            bad = parity(args, base, boards, Path(tmp))
        if args.bench:
            bench(args, base, boards, Path(tmp))
    server.shutdown()
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
