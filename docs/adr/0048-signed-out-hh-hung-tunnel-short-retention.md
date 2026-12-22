# 0048. A signed-out hh is told, a hung tunnel is restarted, retention writes in short transactions

Date: 2026-12-23 · Status: proposed (the owner asked to study the ssh and worker errors and reported that resumes are
not raised) · Extends ADR 0006, 0018, 0034, 0039

## Context
Read from the worker log, the VM journal and the database, 2026-12-14 to 22:
* **hh had signed the worker out on 2026-12-15 and nobody was told.** hh now writes
  `data-qa="login mainmenu_loginButton"`; our exact match `[data-qa=mainmenu_loginButton]` found nothing.
  `/applicant/resumes` keeps its address when signed out and shows «Страница доступна соискателям», so a raise look saw
  no buttons and reported «ok, 0 raised» for a week. The chat read did notice (87 times): it only wrote an event.
  An application pressed «Откликнуться» without a sign-in and ended as «clicked, not confirmed».
* **The tunnel.** Its exits line up with the laptop's standby, to the second; the keeper heals those. What it could not
  heal is an ssh that lives but carries nothing (2026-12-13, 40 minutes).
* **«database is locked» every night at 04:00 Almaty.** Retention was one transaction of 1.5-2.5 minutes, most of it
  the scan of `jobs` (67 s when timed alone). Every other writer gives up after 30 s.
* The worker parsed the plain text of a 500 from the VM as JSON («worker loop error»).

## Decision
* Signed-out selectors match one word of the attribute (`~=`), plus hh's `role-forbidden-page`. A sign-in needed by a
  raise look or a chat read is sent to the owner, once a day while it lasts; a page that was read ends the episode.
  Raise looks go on every half hour: a page load, no click, and raising resumes by itself after the sign-in.
* `jobpipe tunnel` asks `/healthz` through the port every 30 s. Three silent probes (20 s each) in a row end that ssh and
  the loop starts a new one. A refused or closed connection does not count: that is the VM's API restarting. A restart
  after which the API still never answered doubles the patience, up to 24 probes.
* Retention looks rows up without a lock and writes them 200 at a time, repeating the condition in the write. The
  roll-up of `llm_calls` stays one transaction (a crash in between would count a day twice).
* A heartbeat with an error status raises an HTTP error. The pause check before a submit click is asked three times;
  with no answer the form is not sent.

## Consequences
* Retention is no longer all or nothing: a run cut short leaves the rest to the next night.
* A few «database is locked» errors a week came at other hours (18:03, 22:03, 22:05 UTC); their cause is not found.
* The owner still signs in by hand; nothing here signs in or passes a check.
