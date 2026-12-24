"""Laptop SSH tunnel loop: hidden ssh, restarted after it exits; host must be an alias."""
import subprocess

import httpx
import pytest

from jobpipe.worker import tunnel


def test_ssh_command_forwards_to_the_vm_api():
    cmd = tunnel.ssh_command("jobpipe", 18080)
    assert cmd[0] == "ssh" and "BatchMode=yes" in cmd and cmd[-3:] == ["-L", "18080:127.0.0.1:8080", "jobpipe"]


@pytest.mark.parametrize("host", ["-oProxyCommand=calc", "a b", "x;rm", ""])
def test_host_must_be_a_plain_alias(host):
    with pytest.raises(ValueError):
        tunnel.ssh_command(host, 18080)


class Ssh:
    """A fake ssh process: exits by itself after `lives` waits (None: never), or when killed."""

    def __init__(self, lives=0):
        self.lives, self.returncode = lives, None

    def communicate(self, timeout=None):
        if self.returncode is None and self.lives != 0:
            if self.lives is not None:
                self.lives -= 1
            raise subprocess.TimeoutExpired("ssh", timeout)
        self.returncode = 255 if self.returncode is None else self.returncode
        return None, "Connection reset"

    def kill(self):
        self.returncode = 1


def _run(procs, answers=()):
    calls, slept, answers = [], [], iter(answers)

    def popen(cmd, **kw):
        calls.append(kw)
        return procs[len(calls) - 1]

    tunnel.run("jobpipe", 18080, popen=popen, check=lambda: next(answers), sleep=slept.append, rounds=len(procs))
    return calls, slept


def test_loop_restarts_ssh_after_it_exits():
    calls, slept = _run([Ssh(), Ssh(), Ssh()])
    assert len(calls) == 3 and slept == [10, 10, 10] and calls[0]["stdin"] is subprocess.DEVNULL


def test_a_hung_forward_is_ended_after_three_silent_probes_in_a_row():
    hung = Ssh(lives=None)
    _run([hung], ["ok", "silent", "silent", "ok", "silent", "silent", "silent"])
    assert hung.returncode == 1


def test_an_api_that_is_down_does_not_cost_the_tunnel():
    ssh = Ssh(lives=8)
    _run([ssh], ["down"] * 8)                       # the bot restarts: ssh is fine
    assert ssh.returncode == 255                    # it ended by itself, nobody killed it


def test_a_restart_that_did_not_help_makes_the_watchdog_more_patient():
    first, second = Ssh(lives=None), Ssh(lives=5)
    _run([first, second], ["silent"] * 8)           # 3 for the first; the second outlives 5 (its limit is 6)
    assert first.returncode == 1 and second.returncode == 255


@pytest.mark.parametrize("error, state", [(httpx.ReadTimeout("x"), "silent"), (httpx.ConnectError("x"), "down"),
                                          (httpx.RemoteProtocolError("x"), "down"), (None, "ok")])
def test_probe_tells_silence_from_a_refusal(monkeypatch, error, state):
    def get(url, **kw):
        assert url == "http://127.0.0.1:18080/healthz"
        if error:
            raise error
        return httpx.Response(503)

    monkeypatch.setattr(tunnel.httpx, "get", get)
    assert tunnel.probe(18080) == state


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
