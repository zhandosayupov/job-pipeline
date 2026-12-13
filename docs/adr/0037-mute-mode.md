# 0037. Mute mode: `/mute` holds the messages and keeps the worker's windows away

Date: 2026-12-13 · Status: accepted by the owner (asked for a mute mode, "when I don't want to be disturbed") ·
Extends ADR 0028 (a quiet bot) and ADR 0036 (the owner in the window)

## Context
* Everything the owner is told is pushed: captcha alerts, approval cards, results, selfcheck alerts. The worker's
  Edge window comes on screen for a captcha. The only ways to say "not now" were `/pause`, which stops the work
  too, and muting the chat in Telegram, which does nothing about the windows.

## Decision
* `/mute [length]` (`30m`, `2h`, `1.5ч`, `1d`, `до 18:00`; no length: 2 hours; never more than 24) sets the
  control flag `mute.until`. `/unmute` clears it. The quiet ends by itself, so a forgotten `/mute` cannot hide
  things for good.
* While it lasts, every message that goes through the owner's notifier (`QuietNotifier` around the Telegram
  notifier, in the bot and in the oneshot jobs) is **held** in `held_messages` (migration 0008) and `send()` answers
  True: for its caller the message is handled. The same text again (a retried alert) is counted, not stored again;
  200 are kept at most. Files (screenshots, CVs) are not held: the cards they belonged to stay in `/pending`.
* Not affected: replies to the owner's own commands and taps, and the silent edits of the pinned dashboard, which
  shows «🔕 Тишина до HH:MM» (and `/status` too).
* When the quiet ends (the bot looks every minute, `/unmute` at once, or the next message that is sent) what was
  held goes out as **one digest**: the first line of each message, 🔘 for a card, ×n for repeats, 15 lines at
  most, and where to act (`/pending`, `/questions`, `/todo`, `/inbox`). The digest is taken out of the table in
  one step before it is sent and put back when Telegram refuses it: nothing goes twice, nothing is lost.
* The job digest (`run digest`) is the one sender whose content exists nowhere else and which marks its jobs as
  delivered once `send()` says True. While muted it does nothing (exit 0) and its jobs wait for the next digest.
* The worker learns of the quiet in the heartbeat answer (`mute`) and treats the owner like one who is away
  (`OWNER_AWAY_S`): no window comes on screen for a captcha, before or after the click, nobody is waited for, and
  `/view` windows go off the screen too. The question is asked in the very heartbeat that announces the captcha,
  so a quiet that began in the middle of a task counts. The application then fails as it does at night: nothing went
  out, the daily requeue tries again.

## Consequences
* During the quiet nothing arrives except answers the owner asks for. Urgent news (an unknown outcome of a submit,
  a dead task) waits for the digest, 24 hours at most; the dashboard keeps the state, and `/pause` stays the way to
  stop the work itself.
* A captcha met during the quiet costs the application one try of the three the requeue allows.
* No new process: the bot's loop sends the digest, and the timers share the one database.
