"""`jobpipe` command line. Timers call `jobpipe run ...`; the service calls `jobpipe bot`."""
from __future__ import annotations

import argparse
import asyncio
import json
import logging
import os
import shutil
import sys
from pathlib import Path

from .adapters.notifier.telegram import LogNotifier, TelegramNotifier
from .adapters.storage.db import open_db
from .clock import SystemClock
from .config.settings import REPO_ROOT, AppConfig, load_config
from .logging_setup import setup_logging
from .ports.notifier import Notifier
from .services import control
from .services.inbox import mailbox_factory as _mailbox_factory
from .services.llm_router import router_factory as _router_factory
from .services.mute import QuietNotifier
from .services.queue import Queue

log = logging.getLogger("jobpipe")


def _notifier(cfg: AppConfig) -> Notifier:
    token = cfg.secrets.get(cfg.settings.telegram.token_env)
    owner = cfg.settings.telegram.owner_id
    if token and owner:
        # mute mode (ADR 0037): while the owner asked for quiet, messages are held and come as one digest later
        return QuietNotifier(TelegramNotifier(token, owner), cfg.paths.db_path, SystemClock(), cfg.settings.timezone)
    return LogNotifier()


def _kb(cfg: AppConfig):
    """The knowledge base, or None (with a log line) when it is missing or invalid."""
    from .services import kb as kbmod

    try:
        return kbmod.load(cfg.paths.home / "kb")
    except Exception as e:
        log.warning("knowledge base not loaded", extra={"data": {"error": f"{type(e).__name__}: {str(e)[:200]}"}})
        return None


# --- commands ------------------------------------------------------------------------


def cmd_init(cfg: AppConfig, args) -> int:
    """Create JOBPIPE_HOME with example config. Never overwrites existing files."""
    home = cfg.paths.home
    for d in (cfg.paths.config_dir, cfg.paths.data_dir, home / "kb"):
        d.mkdir(parents=True, exist_ok=True)
    example = REPO_ROOT / "config.example"
    for src in sorted(example.glob("*.yaml")):
        dst = cfg.paths.config_dir / src.name
        if not dst.exists():
            shutil.copyfile(src, dst)
            print(f"created {dst}")
    env_file = home / "secrets.env"      # only its path is printed, never its content
    if not env_file.exists() and not Path("/etc/jobpipe/secrets.env").exists():
        shutil.copyfile(REPO_ROOT / "ops" / "secrets.env.example", env_file)
        if os.name != "nt":
            env_file.chmod(0o600)
        print(f"created {env_file.name} in {home} (fill it in; never commit it)")
    guard = home / "leakguard.txt"
    if not guard.exists():
        guard.write_text("# One private string per line (email, phone, full name). Blocks commits.\n",
                         encoding="utf-8")
        print(f"created {guard}")
    open_db(cfg.paths.db_path).close()
    print(f"database ready at {cfg.paths.db_path}")
    return 0


def cmd_migrate(cfg: AppConfig, args) -> int:
    from .adapters.storage.db import connect, migrate

    conn = connect(cfg.paths.db_path)
    applied = migrate(conn)
    print("applied: " + (", ".join(applied) if applied else "nothing, schema is current"))
    return 0


def cmd_bot(cfg: AppConfig, args) -> int:
    from .bot.app import run_bot

    open_db(cfg.paths.db_path).close()
    asyncio.run(run_bot(cfg))
    return 0


def cmd_run(cfg: AppConfig, args) -> int:
    conn = open_db(cfg.paths.db_path)
    code = _run(cfg, conn, args)
    if code == 0:
        from .services.selfcheck import touch

        touch(conn, SystemClock(), args.what)
    if args.what != "queue" or code == 0:            # queue runs every minute: refresh is cheap (hash)
        try:
            from .services import dashboard

            dashboard.refresh(conn, cfg, SystemClock(), _notifier(cfg))
        except Exception:                           # the dashboard must never fail a run
            logging.getLogger(__name__).exception("dashboard refresh failed")
    return code


def _run(cfg: AppConfig, conn, args) -> int:
    if args.what == "queue":
        from .workers.handlers import HANDLERS
        from .workers.runner import Runner

        kb_cache: list = []

        def kb_once():
            if not kb_cache:
                kb_cache.append(_kb(cfg))
            return kb_cache[0]

        def mailbox():
            factory = _mailbox_factory(cfg, kb_once())
            if factory is None:
                raise RuntimeError("Gmail is not configured: GMAIL_APP_PASSWORD in secrets.env")
            return factory()

        def smtp(user: str):
            from .adapters.inbox.smtp import gmail_smtp

            password = cfg.secrets.get("GMAIL_APP_PASSWORD")
            if not password or not user:
                raise RuntimeError("Gmail is not configured: GMAIL_APP_PASSWORD in secrets.env")
            return gmail_smtp(user, password.replace(" ", ""))

        runner = Runner(conn, SystemClock(), cfg, HANDLERS, _notifier(cfg),
                        services={"router": lambda: _router_factory(cfg, conn, kb_once())(), "kb": kb_once,
                                  "mailbox": mailbox, "smtp": smtp})
        types = args.types.split(",") if args.types else None
        summary = runner.run(max_seconds=args.max_seconds, types=types)
        log.info("queue run finished", extra={"data": summary.__dict__})
        return 0 if summary.status in {"ok", "paused", "stopped"} else 1
    if args.what == "retention":
        from .services.retention import prune_screenshots, run_retention

        counts = run_retention(conn, SystemClock(), cfg.settings.retention, dry_run=args.dry_run)
        counts["screenshots"] = prune_screenshots(cfg.paths.data_dir, SystemClock(),
                                                  cfg.settings.retention.screenshots_days, dry_run=args.dry_run)
        print(("dry run, nothing changed: " if args.dry_run else "") +
              ", ".join(f"{k} {v}" for k, v in counts.items()))
        log.info("retention finished", extra={"data": {"dry_run": args.dry_run, **counts}})
        return 0
    if args.what == "collect":
        return _run_collect(cfg, conn, args)
    if args.what == "apply":
        from .services import apply
        from .services.llm_router import router_factory

        q = Queue(conn, SystemClock(), cfg.settings.queue)
        try:
            kb = _kb(cfg)
            qa = apply.answer_questions(conn, SystemClock(), cfg, _notifier(cfg), router_factory(cfg, conn, kb)(), kb)
            print(f"form questions: {qa['answered']} answered from the KB, {qa['for_owner']} left for the owner"
                  + (f" (LLM: {qa['error']})" if qa["error"] else ""))
        except Exception as e:  # a broken KB or LLM must not stop applications
            log.warning("form question batch failed: %s", e)
        back = apply.requeue_failed(conn, SystemClock(), cfg)
        if back:
            print(f"daily requeue: {back} failed application(s) back to the worker")
        try:
            from .services.collect import queue_raise

            if queue_raise(conn, SystemClock(), cfg):
                print("hh: resume raise queued for the worker")
        except Exception as e:  # the raise must never stop applications
            log.warning("hh resume raise not queued: %s", e)
        ids = apply.schedule(conn, SystemClock(), cfg, q, _notifier(cfg), limit=args.limit or 20)
        print(f"scheduled {len(ids)} application(s) for the worker" + (": " + ", ".join(ids) if ids else ""))
        return 0
    if args.what == "inbox":
        from .services import inbox
        from .services.collect import Collector

        kb = _kb(cfg)
        notifier = _notifier(cfg)
        mailbox = _mailbox_factory(cfg, kb)
        if mailbox is None:
            print("Gmail is not configured (GMAIL_APP_PASSWORD, inbox.gmail_user): only stored messages are "
                  "processed", file=sys.stderr)
        q = Queue(conn, SystemClock(), cfg.settings.queue)
        res = inbox.run(conn, SystemClock(), cfg, kb, _router_factory(cfg, conn, kb)(), notifier, q, mailbox,
                        collector=Collector(conn, SystemClock(), cfg, None, notifier))
        cats = ", ".join(f"{k} {v}" for k, v in sorted(res.categories.items())) or "nothing new"
        print(f"fetched {res.fetched}, stored {res.stored} (skipped {res.skipped} not job-related), processed "
              f"{res.processed}: {cats}; drafts {res.drafts}, postings from alerts {res.postings}, "
              f"ghosted {res.ghosted}, errors {res.errors}")
        return 0 if not res.errors else 1
    if args.what == "tailor":
        from .adapters.llm.openai_compat import OpenAICompatTransport
        from .services import kb as kbmod
        from .services import tailor
        from .services.llm_router import Router
        from .services.prompts import PromptStore

        kb = kbmod.load(cfg.paths.home / "kb")
        llm = cfg.llm.model_copy(update={"pii_values": {**cfg.llm.pii_values, **kb.pii_values()}})
        router = Router(conn, SystemClock(), llm, cfg.secrets, OpenAICompatTransport(),
                        PromptStore(cfg.paths.prompts_dir))
        results = tailor.run(conn, SystemClock(), cfg, kb, router, _notifier(cfg),
                             limit=args.limit or cfg.settings.tailor.per_run)
        for r in results:
            print(f"{r.app_id}: {'ready' if r.ok else 'BLOCKED ' + '; '.join(r.blocked)} "
                  f"{' '.join(f'[{k}]' for k in r.artifacts)} {'; '.join(r.notes)}")
        if not results:
            print("no drafts to tailor")
        return 0
    if args.what == "label":
        from .services import cards, label

        notifier = _notifier(cfg)
        res = label.run(conn, SystemClock(), cfg, _router_factory(cfg, conn)(), notifier,
                        limit=args.limit)
        # No message per labeling run (the timer runs it many times a day): the pinned dashboard, refreshed
        # after every run, shows the queue; the summary goes to the log only.
        summary = cards.label_summary(conn, cfg, res.shortlisted_ids)
        if summary is not None:
            log.info("label summary", extra={"data": {"text": summary[0]}})
        print(f"labeled {res.labeled}, shortlisted {res.shortlisted} (protected {res.protected}), "
              f"skipped {res.skipped}, failed batches {res.failed_batches}"
              + (", daily budget reached" if res.budget_stop else ""))
        return 0 if not res.failed_batches or res.labeled else 1
    if args.what == "digest":
        from .services import digest, mute

        if args.dry_run:
            d = digest.build(conn, SystemClock(), cfg.settings.timezone, cfg.sources.digest_max_items)
            print("\n\n---\n\n".join(d.messages))
            return 0
        if mute.is_muted(conn, SystemClock()):
            # a held digest would be marked as sent and then shown as one line: the jobs wait for the next digest
            print("muted (/unmute): the digest waits, the jobs stay pending for the next digest")
            return 0
        sent = digest.send(conn, SystemClock(), _notifier(cfg), cfg.settings.timezone, cfg.sources.digest_max_items)
        if sent is None:
            print("digest not delivered; jobs stay pending for the next digest", file=sys.stderr)
            return 1
        print(f"digest sent: {len(sent.job_ids)} jobs in {len(sent.messages)} message(s)")
        return 0
    print(f"`run {args.what}` arrives in a later sprint", file=sys.stderr)
    return 2


def _run_collect(cfg: AppConfig, conn, args) -> int:
    """Fetch sources. --dry-run works on a temporary copy of the database and prints what it found."""
    import tempfile

    from .adapters.http import Http
    from .adapters.storage.db import connect, migrate
    from .services.backup import backup_db
    from .services.collect import Collector

    h = cfg.sources.http
    http = Http(user_agent=h.user_agent, min_interval_s=h.min_interval_s, host_intervals=h.host_intervals,
                timeout_s=h.timeout_s,
                respect_robots=h.respect_robots)
    only = args.sources.split(",") if args.sources else None
    notifier = _notifier(cfg)
    if args.dry_run:
        tmp = Path(tempfile.mkdtemp(prefix="jobpipe-dry-"))
        copy = backup_db(conn, tmp, SystemClock(), keep=1)
        conn = connect(copy)
        migrate(conn)
        from .adapters.notifier.telegram import RecordingNotifier

        notifier = RecordingNotifier()
    results = Collector(conn, SystemClock(), cfg, http, notifier).run(only)
    for r in results:
        err = f"  {r.errors[0][:100]}" if r.errors else ""
        print(f"{r.source:11} {r.status:8} fetched {r.fetched:4} new {r.new:4} kept {r.kept:4} "
              f"dropped {r.dropped:4} closed {r.closed:3}{err}")
    if args.dry_run:
        rows = conn.execute("SELECT drop_rule, COUNT(*) n FROM jobs WHERE drop_rule IS NOT NULL GROUP BY 1").fetchall()
        print("dropped by rule: " + ", ".join(f"{r['drop_rule']} {r['n']}" for r in rows))
        print("dry run: the real database was not changed")
        conn.close()
        shutil.rmtree(copy.parent, ignore_errors=True)   # /tmp is RAM on Debian 13: never leave the copy
    return 0


def _slept(gap_s: float) -> bool:
    """A 60-second sleep that took several minutes: the machine was in standby. Windows counts that time in
    time.monotonic(), so right after waking every loop looked frozen and the watchdog killed the worker
    (2026-12-14 15:36 and 17:59 UTC)."""
    return gap_s > 5 * 60


def cmd_worker(cfg: AppConfig, args) -> int:
    """Run the browser worker on the laptop (needs: uv sync --group worker; playwright install chromium)."""
    import os

    from .config.settings import parse_env_file
    from .worker.agent import Core, Worker, WorkerCfg
    from .worker.appliers import load_appliers
    from .worker.page import BrowserHosts, CdpPage, PlaywrightPage

    wdir = Path(args.dir).expanduser()
    env = parse_env_file((wdir / "worker.env").read_text(encoding="utf-8")) if (wdir / "worker.env").exists() else {}
    core_url = args.core or env.get("JOBPIPE_CORE_URL") or os.environ.get("JOBPIPE_CORE_URL")
    token = env.get("WORKER_TOKEN") or os.environ.get("WORKER_TOKEN")
    if env.get("JOBPIPE_BROWSER_CHANNEL"):          # msedge / chrome instead of bundled Chromium
        os.environ.setdefault("JOBPIPE_BROWSER_CHANNEL", env["JOBPIPE_BROWSER_CHANNEL"])
    if not core_url or not token:
        print(f"set JOBPIPE_CORE_URL and WORKER_TOKEN in {wdir / 'worker.env'}", file=sys.stderr)
        return 1
    wcfg = WorkerCfg(core_url=core_url, token=token, worker_id=args.id, profiles_dir=wdir / "profiles",
                     mode=args.browser, min_idle_s=args.min_idle, require_ac=args.ac_only,
                     solver=(env.get("JOBPIPE_SOLVER") or args.solver).strip().lower(),
                     platforms=[p.strip() for p in (args.platforms or "").split(",") if p.strip()])
    if wcfg.solver not in ("challenger", "none"):
        print("JOBPIPE_SOLVER in worker.env must be challenger or none", file=sys.stderr)
        return 1
    appliers = load_appliers(wdir / "appliers.yaml" if (wdir / "appliers.yaml").exists()
                             else REPO_ROOT / "config.example" / "appliers.yaml").platforms
    if args.login:
        page = PlaywrightPage(wcfg.profiles_dir / (args.login + args.profile_suffix), mode="visible")
        page.goto(args.login_url or "about:blank")
        input(f"Log in to {args.login} in the opened window, then press Enter here to save the profile...")
        page.close()
        return 0
    # One browser per profile, kept open; each task in its own tab, `--parallel` of them at once (the owner:
    # "any browser opens as many windows as you like on one profile").
    hosts = BrowserHosts(wcfg.profiles_dir, mode=wcfg.mode)
    workers = [Worker(wcfg, appliers, Core(wcfg),
                      lambda platform: CdpPage(hosts, platform + args.profile_suffix),
                      on_view=lambda on: setattr(hosts, "visible", on))
               for _ in range(max(1, args.parallel))]
    if len(workers) == 1:
        workers[0].run_forever()
        return 0
    import threading
    import time

    threads = [threading.Thread(target=w.run_forever, daemon=True, name=f"task-{i}") for i, w in enumerate(workers)]
    for i, t in enumerate(threads):
        t.start()
        time.sleep(5 * i + 1)            # staggered: not two first leases in the same second
    # Watchdog (2026-12-06: every tab froze for hours and the process sat idle): when no loop has come
    # round for WATCHDOG_S, the process exits and the scheduled task starts it again within 5 minutes.
    # A frozen submit becomes an unknown outcome through its expired lease, never a blind retry.
    watchdog_s = 30 * 60
    seen = time.monotonic()
    while any(t.is_alive() for t in threads):
        time.sleep(60)
        now = time.monotonic()
        if _slept(now - seen):          # the laptop was asleep: that time is not a frozen loop
            for w in workers:
                w.beat = now
        seen = now
        stale = [i for i, w in enumerate(workers) if time.monotonic() - w.beat > watchdog_s]
        if len(stale) == len(workers):
            log.error("worker watchdog: no task loop moved for %d min; exiting to be restarted", watchdog_s // 60)
            if sys.platform == "win32":   # the browsers too: a live one keeps its profile locked
                import subprocess

                subprocess.run(["taskkill", "/F", "/T", "/PID", str(os.getpid())], check=False)
            os._exit(3)
    return 0


def cmd_tunnel(cfg: AppConfig, args) -> int:
    """SSH tunnel to the VM's worker API, kept up with no window (laptop, see ops/worker/install-worker.ps1)."""
    from .worker import tunnel

    tunnel.run(args.host, args.port)
    return 0


def cmd_userbot(cfg: AppConfig, args) -> int:
    """Telegram userbot on the laptop (needs: uv sync --group userbot). Reads recruiter chats, saves
    approved replies as drafts; never sends."""
    import os

    from .config.settings import parse_env_file
    from .worker import userbot

    wdir = Path(args.dir).expanduser()
    env = parse_env_file((wdir / "worker.env").read_text(encoding="utf-8")) if (wdir / "worker.env").exists() else {}
    get = lambda k: env.get(k) or os.environ.get(k)  # noqa: E731
    missing = [k for k in ("JOBPIPE_CORE_URL", "WORKER_TOKEN", "TG_API_ID", "TG_API_HASH") if not get(k)]
    if missing:
        print(f"set {', '.join(missing)} in {wdir / 'worker.env'}", file=sys.stderr)
        return 1
    ucfg = userbot.UserbotCfg(core_url=get("JOBPIPE_CORE_URL"), token=get("WORKER_TOKEN"),
                              api_id=int(get("TG_API_ID")), api_hash=get("TG_API_HASH"),
                              session=wdir / "userbot.session")
    asyncio.run(userbot.login(ucfg) if args.login else userbot.serve(ucfg))
    return 0


def cmd_kb(cfg: AppConfig, args) -> int:
    """`kb check`: validate the knowledge base and run the truth gate over its own wordings."""
    from .services import kb as kbmod
    from .services.truth import TruthGate

    kb_dir = Path(args.dir) if args.dir else cfg.paths.home / "kb"
    if args.action == "extract":
        from .services import kb_extract

        if not args.file:
            print("usage: jobpipe kb extract <cv.md>", file=sys.stderr)
            return 2
        conn = open_db(cfg.paths.db_path)
        try:
            kb = kbmod.load(kb_dir)       # its name, email, phone are pseudonymized in the request
        except Exception as e:
            # Without the profile, the name/email/phone in the CV could not be pseudonymized.
            print(f"fill {kb_dir}/profile.yaml first (it is what gets pseudonymized): {e}", file=sys.stderr)
            return 1
        # router without the profile's values: nothing is restored into the draft (see kb_extract.extract)
        res = kb_extract.extract(_router_factory(cfg, conn)(), Path(args.file).read_text(encoding="utf-8"),
                                 kb.pii_values())
        path = kb_extract.write_draft(res, kb_dir)
        print(f"{len(res.roles)} roles, {len(res.facts)} facts -> {path} (review it; facts.yaml is untouched)")
        if res.dropped:
            # the reasons quote CV content: they are in the draft file's header, not on the console
            print(f"  {len(res.dropped)} item(s) dropped by the checks: see the header of {path.name}")
        return 0
    try:
        kb = kbmod.load(kb_dir)
    except Exception as e:
        print(f"knowledge base in {kb_dir} is invalid: {e}", file=sys.stderr)
        return 1
    gate = TruthGate(kb)
    problems = []
    for f in kb.facts:
        for w in f.wordings():
            rep = gate.check(w)
            problems += [f"{f.id}: {c.kind} «{c.text}» not backed (add it to the fact's tech or wording)"
                         for c in rep.unmatched]
    unbacked_skills = [s for items in kb.profile.skills.values() for s in items
                       if s.lower() not in {t.lower() for f in kb.facts for t in f.tech}]
    print(f"{kb_dir}: {len(kb.roles)} roles, {len(kb.facts)} facts, {len(kb.answers)} answers, "
          f"{len(kb.technologies())} technologies")
    for p in problems:
        print("  ! " + p)
    if unbacked_skills:
        print("  ? skills not shown by any fact (allowed, but a reviewer may ask): " + ", ".join(unbacked_skills))
    return 1 if problems else 0


def cmd_jobs(cfg: AppConfig, args) -> int:
    """Inspect jobs: `jobs list --state prefiltered`, `jobs dropped` (audit the filters)."""
    conn = open_db(cfg.paths.db_path)
    if args.action == "refilter":
        from .services.collect import Collector

        back = Collector(conn, SystemClock(), cfg, None, None).refilter_dropped(days=args.days)
        print(f"{back} dropped job(s) pass the current filters and go on to labeling")
        return 0
    if args.action == "regate":
        from .services.funnel import regate

        r = regate(conn, SystemClock(), cfg, dry_run=args.dry_run)
        verb = "would move" if args.dry_run else "moved"
        detail = ", ".join(f"{k} {v}" for k, v in sorted(r.reasons.items())) or "none"
        print(f"{r.checked} shortlisted job(s) checked; {verb} {r.skipped} to skipped ({detail})")
        return 0
    if args.action == "dropped":
        rows = conn.execute(
            "SELECT id, title, company, drop_rule, data_json FROM jobs WHERE state = 'dropped' "
            "ORDER BY updated_at DESC LIMIT ?", (args.limit,)).fetchall()
        for r in rows:
            print(f"{r['drop_rule'] or '':16} {r['company'][:24]:24} {r['title'][:60]}")
        return 0
    q = "SELECT id, state, company, title, url, digested_at FROM jobs"
    params: tuple = ()
    if args.state:
        q += " WHERE state = ?"
        params = (args.state,)
    for r in conn.execute(q + " ORDER BY created_at DESC LIMIT ?", (*params, args.limit)).fetchall():
        mark = "*" if r["digested_at"] else " "
        print(f"{mark} {r['state']:11} {r['company'][:24]:24} {r['title'][:55]:55} {r['url']}")
    return 0


def cmd_funnel(cfg: AppConfig, args) -> int:
    """Answer rate of sent applications by platform, track, level, legal, years, score, age, ..."""
    from .services.funnel import DIMENSIONS, funnel, render

    dims = tuple(args.by.split(",")) if args.by else DIMENSIONS
    bad = [d for d in dims if d not in DIMENSIONS]
    if bad:
        print(f"unknown dimension(s): {', '.join(bad)}; choose from {', '.join(DIMENSIONS)}")
        return 2
    from .services.funnel import submit_unknown

    conn = open_db(cfg.paths.db_path)
    print(render(funnel(conn, dims), unknown=submit_unknown(conn)))
    return 0


def cmd_effects(cfg: AppConfig, args) -> int:
    """List or resolve side effects whose outcome needs the owner's decision (ADR 0014)."""
    conn = open_db(cfg.paths.db_path)
    se = control.SideEffects(conn, SystemClock())
    if args.action == "resolve":
        try:
            se.resolve(args.key, args.outcome)
        except KeyError:
            print(f"no side effect with key {args.key!r}", file=sys.stderr)
            return 1
        print(f"{args.key}: {args.outcome}")
        return 0
    rows = conn.execute(
        "SELECT key, kind, status, updated_at FROM side_effects WHERE status = ? ORDER BY updated_at DESC LIMIT 50",
        (args.status,),
    ).fetchall()
    for r in rows:
        print(f"{r['key']:<50} {r['kind']:<12} {r['status']:<8} {r['updated_at']}")
    return 0


def cmd_task(cfg: AppConfig, args) -> int:
    conn = open_db(cfg.paths.db_path)
    q = Queue(conn, SystemClock(), cfg.settings.queue)
    if args.action == "add":
        payload = json.loads(args.payload) if args.payload else {}
        task_id, created = q.enqueue(args.type, payload, idempotency_key=args.key, max_attempts=args.max_attempts)
        print(f"task #{task_id} {'created' if created else 'already exists'}")
        return 0
    rows = conn.execute(
        "SELECT id, type, status, attempts, max_attempts, next_run_at, last_error FROM tasks "
        + ("WHERE status = ? " if args.status else "")
        + "ORDER BY id DESC LIMIT 30",
        (args.status,) if args.status else (),
    ).fetchall()
    for r in rows:
        err = f"  {r['last_error'][:60]}" if r["last_error"] else ""
        print(f"#{r['id']:<5} {r['type']:<18} {r['status']:<8} {r['attempts']}/{r['max_attempts']}  "
              f"next {r['next_run_at']}{err}")
    return 0


def cmd_pause(cfg: AppConfig, args) -> int:
    from .bot.app import BotService

    open_db(cfg.paths.db_path).close()
    print(BotService(cfg).pause())
    return 0


def cmd_resume(cfg: AppConfig, args) -> int:
    from .bot.app import BotService

    open_db(cfg.paths.db_path).close()
    print(BotService(cfg).resume())
    return 0


def cmd_status(cfg: AppConfig, args) -> int:
    from .bot.app import BotService

    open_db(cfg.paths.db_path).close()
    print(BotService(cfg).status_text())
    return 0


def cmd_llm(cfg: AppConfig, args) -> int:
    from .workers.handlers import PingOut

    conn = open_db(cfg.paths.db_path)
    router = _router_factory(cfg, conn)()
    try:
        result = router.complete("ping", {"word": args.word}, schema=PingOut)
    except Exception as e:
        print(f"failed: {e}", file=sys.stderr)
        return 1
    print(f"{result.provider} ({result.model}) answered in {result.latency_ms} ms: {result.data}")
    print("route: " + "; ".join(result.attempts))
    return 0


def cmd_backup(cfg: AppConfig, args) -> int:
    from .services.backup import backup_db, upload

    conn = open_db(cfg.paths.db_path)
    if args.verify:
        from .services.backup import verify_restore

        files = sorted((cfg.paths.data_dir / "backups").glob("jobpipe-*.db"))
        if not files:
            print("no backups yet", file=sys.stderr)
            return 1
        counts = verify_restore(files[-1], cfg.paths.data_dir / "restore-test")
        print(f"restore test ok: {files[-1].name} " + ", ".join(f"{k} {v}" for k, v in counts.items()))
        return 0
    path = backup_db(conn, cfg.paths.data_dir / "backups", SystemClock(), keep=cfg.settings.backup.keep)
    print(f"backup written: {path}")
    if cfg.settings.backup.upload_cmd:
        if control.is_paused(conn):
            print("paused: upload skipped")
        else:
            upload(path, cfg.settings.backup.upload_cmd)
            print("uploaded")
    from .services.selfcheck import touch

    touch(conn, SystemClock(), "backup")
    return 0


def cmd_selfcheck(cfg: AppConfig, args) -> int:
    from .services import selfcheck

    conn = open_db(cfg.paths.db_path)
    from .services.inbox import remind

    notifier = _notifier(cfg)
    checks = selfcheck.run(conn, SystemClock(), cfg, notifier, router_factory=_router_factory(cfg, conn))
    remind(conn, SystemClock(), cfg, notifier)       # hourly, also at night (the inbox runs 08-23)
    for c in checks:
        print(f"{'ok  ' if c.ok else 'FAIL'} {c.name}{': ' + c.detail if c.detail else ''}")
    return 0 if all(c.ok for c in checks) else 1


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(prog="jobpipe")
    p.add_argument("--home", help="JOBPIPE_HOME (default: env or ~/.jobpipe)")
    sub = p.add_subparsers(dest="cmd", required=True)
    sub.add_parser("init", help="create JOBPIPE_HOME with example config").set_defaults(fn=cmd_init)
    sub.add_parser("migrate", help="apply database migrations").set_defaults(fn=cmd_migrate)
    sub.add_parser("bot", help="run the resident Telegram bot + /healthz").set_defaults(fn=cmd_bot)

    run = sub.add_parser("run", help="oneshot job, started by a timer")
    run.add_argument("what", choices=["queue", "retention", "collect", "label", "tailor", "apply", "inbox", "digest"])
    run.add_argument("--max-seconds", type=float, default=None)
    run.add_argument("--types", help="comma-separated task types to take")
    run.add_argument("--sources", help="collect: comma-separated source names (also runs disabled ones)")
    run.add_argument("--limit", type=int, help="label/tailor/apply: at most this many items")
    run.add_argument("--dry-run", action="store_true",
                     help="retention/collect: work on a copy, change nothing; digest: print instead of sending")
    run.set_defaults(fn=cmd_run)

    wk = sub.add_parser("worker", help="browser worker for the laptop (S4)")
    wk.add_argument("--dir", default="~/.jobpipe-worker", help="worker.env, appliers.yaml, profiles/")
    wk.add_argument("--core", help="VM API URL, e.g. http://100.x.y.z:8080 (default: worker.env)")
    wk.add_argument("--id", default="laptop")
    wk.add_argument("--browser", choices=["offscreen", "visible", "headless"], default="offscreen",
                    help="offscreen: a normal Edge window outside the screen (default); visible; headless")
    wk.add_argument("--min-idle", type=float, default=0,
                    help="wait this many seconds without keyboard/mouse input (0: work alongside the owner)")
    wk.add_argument("--ac-only", action="store_true", help="work only on AC power (default: also on battery)")
    wk.add_argument("--solver", choices=["challenger", "none"], default="challenger",
                    help="captcha: try the free local solver first (default) or never")
    wk.add_argument("--parallel", type=int, default=2,
                    help="tasks at once, each in its own tab of the platform's browser (default 2)")
    wk.add_argument("--platforms", help="only these platforms' tasks, e.g. greenhouse,lever,ashby,generic "
                                        "(a second worker; empty: all)")
    wk.add_argument("--profile-suffix", default="", help="own browser profiles for a second worker, e.g. @2")
    wk.add_argument("--login", metavar="PLATFORM", help="open a visible browser to log in once (e.g. hh)")
    wk.add_argument("--login-url", help="page to open for --login, e.g. https://hh.kz/account/login")
    wk.set_defaults(fn=cmd_worker)

    tn = sub.add_parser("tunnel", help="keep an SSH tunnel to the VM's worker API up (laptop)")
    tn.add_argument("--host", default="jobpipe", help="ssh host alias from ~/.ssh/config")
    tn.add_argument("--port", type=int, default=18080, help="local port; worker.env JOBPIPE_CORE_URL uses it")
    tn.set_defaults(fn=cmd_tunnel)

    ub = sub.add_parser("userbot", help="Telegram userbot for recruiter chats on the laptop (S5)")
    ub.add_argument("--dir", default="~/.jobpipe-worker", help="worker.env and the session file")
    ub.add_argument("--login", action="store_true", help="log in once (phone + code), then exit")
    ub.set_defaults(fn=cmd_userbot)

    kbp = sub.add_parser("kb", help="knowledge base tools")
    kbp.add_argument("action", choices=["check", "extract"])
    kbp.add_argument("file", nargs="?", help="extract: your CV as text/markdown")
    kbp.add_argument("--dir", help="kb directory (default: $JOBPIPE_HOME/kb)")
    kbp.set_defaults(fn=cmd_kb)

    jobs = sub.add_parser("jobs", help="inspect collected jobs")
    jobs.add_argument("action", choices=["list", "dropped", "refilter", "regate"])
    jobs.add_argument("--dry-run", action="store_true", help="regate: only count")
    jobs.add_argument("--days", type=int, default=30, help="refilter: jobs dropped in the last N days")
    jobs.add_argument("--state")
    jobs.add_argument("--limit", type=int, default=30)
    jobs.set_defaults(fn=cmd_jobs)

    fn = sub.add_parser("funnel", help="answer rate of sent applications, by segment")
    fn.add_argument("--by", help="comma-separated: platform,track,level,legal,years,score,age,variant,country,delivery")
    fn.set_defaults(fn=cmd_funnel)

    eff = sub.add_parser("effects", help="external actions whose outcome needs your decision")
    eff_sub = eff.add_subparsers(dest="action", required=True)
    el = eff_sub.add_parser("list")
    el.add_argument("--status", default="unknown", choices=["planned", "done", "failed", "unknown"])
    er = eff_sub.add_parser("resolve")
    er.add_argument("key")
    er.add_argument("outcome", choices=["done", "failed", "reset"],
                    help="done: it happened · failed: it did not, keep blocked · reset: allow it again")
    eff.set_defaults(fn=cmd_effects)

    task = sub.add_parser("task", help="queue tools")
    task_sub = task.add_subparsers(dest="action", required=True)
    add = task_sub.add_parser("add")
    add.add_argument("type")
    add.add_argument("--payload", help="JSON object")
    add.add_argument("--key", help="idempotency key")
    add.add_argument("--max-attempts", type=int)
    lst = task_sub.add_parser("list")
    lst.add_argument("--status", choices=["pending", "running", "done", "dead"])
    task.set_defaults(fn=cmd_task)

    sub.add_parser("pause", help="kill switch on").set_defaults(fn=cmd_pause)
    sub.add_parser("resume", help="kill switch off").set_defaults(fn=cmd_resume)
    sub.add_parser("status", help="print /status").set_defaults(fn=cmd_status)

    llm = sub.add_parser("llm", help="LLM tools")
    llm.add_argument("action", choices=["ping"])
    llm.add_argument("--word", default="pong")
    llm.set_defaults(fn=cmd_llm)

    bk = sub.add_parser("backup", help="online SQLite backup (+ optional upload)")
    bk.add_argument("--verify", action="store_true", help="restore test of the latest backup instead")
    bk.set_defaults(fn=cmd_backup)
    sub.add_parser("selfcheck", help="production checks; alerts once per failure (S6)").set_defaults(
        fn=cmd_selfcheck)
    return p


LOG_CAP_BYTES = 5 * 1024 * 1024


def _windowless_output(command: str) -> None:
    """Under pythonw (no console, used so laptop tasks show no window) stdout and stderr are None:
    send them to ~/.jobpipe-worker/logs/<command>.log, started afresh past 5 MB."""
    if sys.stdout is not None and sys.stderr is not None:
        return
    logs = Path.home() / ".jobpipe-worker" / "logs"
    logs.mkdir(parents=True, exist_ok=True)
    path = logs / f"{command}.log"
    mode = "w" if path.exists() and path.stat().st_size > LOG_CAP_BYTES else "a"
    stream = open(path, mode, encoding="utf-8", buffering=1)  # noqa: SIM115 - lives as long as the process
    sys.stdout = sys.stdout or stream
    sys.stderr = sys.stderr or stream


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    # a second worker (--id laptop-2) logs to worker-laptop-2.log, not into the first one's file
    _windowless_output(args.cmd if getattr(args, "id", "laptop") in (None, "laptop") else f"{args.cmd}-{args.id}")
    cfg = load_config(Path(args.home) if args.home else None)
    setup_logging(cfg.settings.log_level, cfg.secrets.values())
    return args.fn(cfg, args)


if __name__ == "__main__":
    raise SystemExit(main())
