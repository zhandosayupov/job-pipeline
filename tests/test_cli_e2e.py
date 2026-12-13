"""End-to-end through the real CLI entry point, offline: init → enqueue → run → status."""
from jobpipe.cli import main


def test_cli_end_to_end(tmp_path, monkeypatch, capsys):
    monkeypatch.setenv("JOBPIPE_SECRETS", str(tmp_path / "none.env"))
    home = str(tmp_path / "home")
    assert main(["--home", home, "init"]) == 0
    assert (tmp_path / "home" / "config" / "llm.yaml").exists()
    assert main(["--home", home, "task", "add", "selftest.ok", "--key", "demo"]) == 0
    assert main(["--home", home, "task", "add", "selftest.ok", "--key", "demo"]) == 0
    out = capsys.readouterr().out
    assert "created" in out and "already exists" in out
    assert main(["--home", home, "run", "queue", "--max-seconds", "5"]) == 0
    assert main(["--home", home, "task", "list"]) == 0
    assert "done" in capsys.readouterr().out
    assert main(["--home", home, "pause"]) == 0
    assert main(["--home", home, "run", "queue", "--max-seconds", "5"]) == 0  # paused: exits cleanly
    assert main(["--home", home, "status"]) == 0
    assert "ВКЛЮЧЕНА" in capsys.readouterr().out
    assert main(["--home", home, "backup"]) == 0
    assert list((tmp_path / "home" / "data" / "backups").glob("*.db"))


def test_cli_llm_ping_without_keys_fails_cleanly(tmp_path, monkeypatch, capsys):
    monkeypatch.setenv("JOBPIPE_SECRETS", str(tmp_path / "none.env"))
    monkeypatch.delenv("GEMINI_API_KEY", raising=False)
    home = str(tmp_path / "home")
    main(["--home", home, "init"])
    assert main(["--home", home, "llm", "ping"]) == 1
    assert "no key GEMINI_API_KEY" in capsys.readouterr().err


def test_cli_digest_dry_run_and_jobs(tmp_path, monkeypatch, capsys):
    monkeypatch.setenv("JOBPIPE_SECRETS", str(tmp_path / "none.env"))
    home = str(tmp_path / "home")
    main(["--home", home, "init"])
    assert (tmp_path / "home" / "config" / "sources.yaml").exists()
    assert main(["--home", home, "run", "digest", "--dry-run"]) == 0
    assert "Новых вакансий нет" in capsys.readouterr().out
    assert main(["--home", home, "jobs", "list"]) == 0
    assert main(["--home", home, "jobs", "dropped"]) == 0


def test_cli_run_apply_queues_the_hh_raise_once_per_half_hour(tmp_path, monkeypatch, capsys):
    """`run apply` ticks every 15 minutes and asks for the resume raise (ADR 0039); the apply step swallows errors
    of its helpers, so only an end-to-end run shows that the call is really made."""
    monkeypatch.setenv("JOBPIPE_SECRETS", str(tmp_path / "none.env"))
    home = str(tmp_path / "home")
    main(["--home", home, "init"])
    sources = tmp_path / "home" / "config" / "sources.yaml"
    text = sources.read_text(encoding="utf-8")
    assert "  hh:\n    enabled: false" in text
    sources.write_text(text.replace("  hh:\n    enabled: false", "  hh:\n    enabled: true"), encoding="utf-8")
    assert main(["--home", home, "run", "apply"]) == 0
    assert "hh: resume raise queued for the worker" in capsys.readouterr().out
    assert main(["--home", home, "run", "apply"]) == 0                       # the next tick, seconds later: not again
    assert "resume raise queued" not in capsys.readouterr().out
    assert main(["--home", home, "task", "list"]) == 0
    assert capsys.readouterr().out.count("hh.raise") == 1
