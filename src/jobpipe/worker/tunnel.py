"""`jobpipe tunnel`: keeps an SSH tunnel to the VM's worker API up on the laptop, with no window.

Runs `ssh -N -L <port>:127.0.0.1:8080 <host>` hidden (CREATE_NO_WINDOW) and starts it again a few
seconds after it exits: sleep, a closed lid or a dropped network end the ssh process, and this loop
brings it back. The host is an alias from ~/.ssh/config whose key needs no prompt (BatchMode).
"""
from __future__ import annotations

import logging
import re
import subprocess
import sys
import time
from collections.abc import Callable

log = logging.getLogger("jobpipe.tunnel")
HOST = re.compile(r"^[A-Za-z0-9._-]+$")


def ssh_command(host: str, local_port: int, remote_port: int = 8080) -> list[str]:
    if not HOST.match(host):
        raise ValueError(f"not an ssh host alias: {host!r}")
    return ["ssh", "-N", "-o", "BatchMode=yes", "-o", "ExitOnForwardFailure=yes",
            "-o", "ServerAliveInterval=30", "-o", "ServerAliveCountMax=3",
            "-L", f"{int(local_port)}:127.0.0.1:{int(remote_port)}", host]


def run(host: str, local_port: int, *, remote_port: int = 8080, retry_s: float = 10,
        runner: Callable[..., subprocess.CompletedProcess] = subprocess.run,
        sleep: Callable[[float], None] = time.sleep, rounds: int | None = None) -> None:
    cmd = ssh_command(host, local_port, remote_port)
    flags = getattr(subprocess, "CREATE_NO_WINDOW", 0) if sys.platform == "win32" else 0
    n = 0
    while rounds is None or n < rounds:
        n += 1
        started = time.monotonic()
        try:
            r = runner(cmd, creationflags=flags, stdin=subprocess.DEVNULL, capture_output=True, text=True)
            log.warning("ssh tunnel exited (%s) after %.0f s: %s", r.returncode, time.monotonic() - started,
                        (r.stderr or "").strip()[-300:])
        except OSError as e:
            log.warning("ssh tunnel could not start: %s", e)
        sleep(retry_s)
