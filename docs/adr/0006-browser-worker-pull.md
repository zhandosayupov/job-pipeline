# 0006. Browser worker and userbot on the owner's laptop, pulling tasks

Date: 2026-11-26 · Status: accepted (implemented in S4 and S5)

## Context
Logging in to hh.kz, LinkedIn or Telegram from a US datacenter IP triggers security checks, and
Chromium needs 400–700 MB, which the VM lacks. The laptop has a residential KZ IP but sits behind NAT.

## Decision
* A small `worker-agent` runs on the laptop, started by Windows Task Scheduler at logon, hidden,
  restarted on failure, process priority BELOW_NORMAL.
* It long-polls the core (`GET /worker/lease`, 25 s) over Tailscale with a bearer token, executes
  the task, posts the result and artifacts back. Leases have heartbeats; the pause flag comes back
  in every heartbeat and is checked immediately before a submit click.
* Chromium starts per batch with a dedicated persistent profile per platform and closes after it.
  Applying runs only on AC power and after N minutes without user input (configurable).
* The Telethon userbot runs inside the same process.
* The core tracks worker heartbeats; `/status` shows the worker, and the bot alerts when it is
  offline during an apply window.
* Where the browser runs (`laptop` or `vm`) is a config value.

## Consequences
Applications wait while the laptop is off. Tasks carry a TTL; expired ones go back to the owner.

## Update (2026-12-01)

The worker now drives the installed Edge (`JOBPIPE_BROWSER_CHANNEL=msedge`) in a normal window kept
off the screen (`--browser offscreen`), shown only for a captcha or a code. It works on battery and
does not wait for the owner to be idle by default (`--ac-only` and `--min-idle N` opt back in). The
owner reaches the core over an SSH tunnel (`jobpipe tunnel`) instead of Tailscale; both work.

## Update (2026-12-13): the window never steals the focus and never flashes
The off-screen Edge window used to ask Windows for the foreground (a new tab, `bring_to_front` for a captcha).
Windows refuses that for a background process, so the window stayed behind the owner's apps (a captcha nobody
saw, the wait ran out) and its taskbar button turned orange and stayed so for hours. Now `show()` raises the
window by hand (`SetWindowPos` top-most, no activation, so no keystroke lands in it), and `hide()` puts it back; a
hidden window's flash is cleared every 2 s by the browser host (`worker/system.py`). The owner's own Edge
windows are never touched: windows are picked by their corner (the shown position) or by sitting off the screen.

## Update (2026-12-13, later): a task keeps the laptop awake, and a lost browser is not a failed application
* The owner's laptop idles in connected standby. Each entry and exit cut Edge's debugging socket and the tunnel to the
  VM under a running task: 16 browser and connection errors between 03:13 and 03:46 UTC, every one at a standby event
  in the Windows System log. A task now holds `SetThreadExecutionState(ES_SYSTEM_REQUIRED)` from lease to result
  (`system.keep_awake`, per worker thread). The display may still turn off, the lid and the power button still sleep
  the machine, and nothing is held while the worker waits for work.
* A browser lost under a task (`TargetClosedError`, a closed socket) is reported with `infra`, like one that did not
  start: the VM puts the application back for 30 minutes without counting a failed try, and the owner hears once in
  six hours. After the click it stays an unknown outcome, as before. Errors reach the owner as one line, without
  Playwright's «Call log» (`worker/errors.py`).
* Recruitee's checkbox is an `<input>` one pixel wide under a `<label for=…>` that covers it. `check()` is refused,
  and the fallback waited 30 s for a label around the input (4 failed fills on 2026-12-13). The label is clicked at its
  edge and the state is read back; nothing waits for an element that is not there.
