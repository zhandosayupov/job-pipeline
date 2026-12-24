"""`jobpipe tunnel`: keeps an SSH tunnel to the VM's worker API up on the laptop, with no window.

Runs `ssh -N -L <port>:127.0.0.1:8080 <host>` hidden (CREATE_NO_WINDOW) and starts it again a few
seconds after it exits: sleep, a closed lid or a dropped network end the ssh process, and this loop
brings it back. The host is an alias from ~/.ssh/config whose key needs no prompt (BatchMode).

An ssh that lives but carries nothing is ended too (ADR 0048): on 2026-12-13 its keepalives were answered while
every request through the port hung for 40 minutes. The loop asks /healthz through the port; only silence counts.
A connection that is refused or closed means the VM's API is restarting, and a new ssh would not help that.
"""
from __future__ import annotations

import logging
import re
import subprocess
import sys
import time
from collections.abc import Callable

import httpx

log = logging.getLogger("jobpipe.tunnel")
HOST = re.compile(r"^[A-Za-z0-9._-]+$")
PROBE_EVERY_S = 30
PROBE_TIMEOUT_S = 20        # the VM swaps: a slow answer is an answer
HUNG_AFTER = 3              # silent probes in a row
HUNG_MAX = 24               # a restart that did not help doubles the patience, up to this many


def ssh_command(host: str, local_port: int, remote_port: int = 8080) -> list[str]:
    if not HOST.match(host):
        raise ValueError(f"not an ssh host alias: {host!r}")
    return ["ssh", "-N", "-o", "BatchMode=yes", "-o", "ExitOnForwardFailure=yes",
            "-o", "ServerAliveInterval=30", "-o", "ServerAliveCountMax=3",
            "-L", f"{int(local_port)}:127.0.0.1:{int(remote_port)}", host]


def probe(local_port: int) -> str:
    """ok: the API answered (any status); silent: nothing came back in time; down: refused or closed at once."""
    try:
        httpx.get(f"http://127.0.0.1:{int(local_port)}/healthz", timeout=PROBE_TIMEOUT_S, trust_env=False)
        return "ok"
    except httpx.TimeoutException:
        return "silent"
    except httpx.HTTPError:
        return "down"


def watch(proc, check: Callable[[], str], patience: int) -> tuple[str, bool, bool]:
    """Wait for ssh to exit, probing meanwhile; end it after `patience` silent probes in a row.
    Returns its stderr, whether it was ended here, and whether the API ever answered through it."""
    silent, answered = 0, False
    while True:
        try:
            _, err = proc.communicate(timeout=PROBE_EVERY_S)      # keeps draining stderr between timeouts
            return err or "", False, answered
        except subprocess.TimeoutExpired:
            state = check()
        answered = answered or state == "ok"
        silent = silent + 1 if state == "silent" else 0
        if silent >= patience:
            proc.kill()
            _, err = proc.communicate()
            return err or "", True, answered


def run(host: str, local_port: int, *, remote_port: int = 8080, retry_s: float = 10,
        popen: Callable[..., subprocess.Popen] = subprocess.Popen,
        check: Callable[[], str] | None = None,
        sleep: Callable[[float], None] = time.sleep, rounds: int | None = None) -> None:
    cmd = ssh_command(host, local_port, remote_port)
    flags = getattr(subprocess, "CREATE_NO_WINDOW", 0) if sys.platform == "win32" else 0
    check = check or (lambda: probe(local_port))
    patience, n = HUNG_AFTER, 0
    while rounds is None or n < rounds:
        n += 1
        started = time.monotonic()
        try:
            proc = popen(cmd, creationflags=flags, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                         stderr=subprocess.PIPE, text=True)
            err, hung, answered = watch(proc, check, patience)
            if answered:
                patience = HUNG_AFTER
            elif hung:
                patience = min(patience * 2, HUNG_MAX)
            log.warning("ssh tunnel %s (%s) after %.0f s: %s", "hung and was ended" if hung else "exited",
                        proc.returncode, time.monotonic() - started, err.strip()[-300:])
        except OSError as e:
            log.warning("ssh tunnel could not start: %s", e)
        sleep(retry_s)
