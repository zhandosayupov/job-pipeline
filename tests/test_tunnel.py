"""Laptop SSH tunnel loop: hidden ssh, restarted after it exits; host must be an alias."""
import subprocess

import pytest

from jobpipe.worker import tunnel


def test_ssh_command_forwards_to_the_vm_api():
    cmd = tunnel.ssh_command("jobpipe", 18080)
    assert cmd[0] == "ssh" and "BatchMode=yes" in cmd and cmd[-3:] == ["-L", "18080:127.0.0.1:8080", "jobpipe"]


@pytest.mark.parametrize("host", ["-oProxyCommand=calc", "a b", "x;rm", ""])
def test_host_must_be_a_plain_alias(host):
    with pytest.raises(ValueError):
        tunnel.ssh_command(host, 18080)


def test_loop_restarts_ssh_after_it_exits():
    calls, slept = [], []

    def runner(cmd, **kw):
        calls.append((cmd, kw.get("stdin")))
        return subprocess.CompletedProcess(cmd, 255, "", "Connection reset")

    tunnel.run("jobpipe", 18080, runner=runner, sleep=slept.append, rounds=3)
    assert len(calls) == 3 and slept == [10, 10, 10] and calls[0][1] is subprocess.DEVNULL


def test_windowless_output_goes_to_a_log_file(tmp_path, monkeypatch):
    import sys

    from jobpipe import cli

    monkeypatch.setattr(cli.Path, "home", lambda: tmp_path)
    monkeypatch.setattr(sys, "stdout", None)
    monkeypatch.setattr(sys, "stderr", None)
    cli._windowless_output("worker")
    print("hello")
    sys.stdout.flush()
    assert "hello" in (tmp_path / ".jobpipe-worker" / "logs" / "worker.log").read_text(encoding="utf-8")
