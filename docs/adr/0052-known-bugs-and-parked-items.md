# 0052. A stuck site waits a day; every LLM provider is pinged; a filled answer can be kept

Date: 2026-12-23 · Status: proposed (waits for the owner's review) · Extends ADR 0024, 0025, 0038

## Context
The rewrite in Rust turned up two bugs that both versions shared, and `docs/TODO.md` held small items that needed no
decision of the owner's. They are done together, in both versions where the code exists in both.

## Decision
**Bugs**
* **arbeitnow**: the visa listing is read before the API's pages. Before, the first page was stored without the visa
  note, and its jobs stayed "wanted", so the run read up to 25 pages.
* **A cut label answer**: the batch is asked again in two halves. The labeler had looked for words the router never
  writes. When one half fails too, its jobs are left for the next run and not counted as misses.
* **Form answers** (Python; the Rust version follows with stage 4). An option of a list is matched by whole words: "Not
  sure" had picked "No", "female engineer" had picked "Male". No match means a question to the owner. The top of a
  published salary reads "$120k", keeps two amounts in a row apart, and an unbelievable amount (10 million or more) gives
  the policy's floor. Millions ("$1.5M") are still not read.
* **Role dates** in `kb/facts.yaml` are checked when it is read: YYYY-MM or YYYY (a day is cut off). Month 00 had
  become December, and month 13 hung the truth gate.
* **Mail**: the certificate of Gmail's IMAP and SMTP servers is checked (Python's own default does not, and the app
  password goes over that connection). An odd answer to the goodbye no longer makes a sent message look unsent. A mail
  without a Message-ID gets the same id in every process, so it is not stored twice.
* **Time zones of invitations**: Outlook's names ("W. Europe Standard Time") and long TZIDs are understood; they had
  meant the owner's own zone, hours off.
* **Smaller**: `/mute 1 месяц` is refused instead of meaning a minute; one automatic application per company also when
  its name is in Cyrillic; a card is shown when its letter file is gone; the kill switch goes on past a process it may
  not stop.

* **Saved answers**: undoing the only one no longer breaks `kb/answers.yaml`; an answer made of separators is not saved.

**Applying**
* **A lost worker lease never frees the key of a sent application**: only an unknown outcome is retried. A late form
  result no longer reserves a submit that will not happen.
* **A site is left alone** after `policy.yaml: pause_site_after_failures` applications in a row (5; null = off) failed
  for the same reason of the site's own: its captcha, sign-in, submit button, a page that leads away or times out, hh's
  refusal of the resume. A form question without an answer, a closed job or a lost connection never counts. The wait is
  24 hours from the latest failure, then one application is the test, and the rest wait for its result: one more failure
  starts the next wait, one success ends it. The owner gets one silent message a day.
* **A Telegram post that links to nothing outside Telegram** goes to `/pending` at once instead of after three tries.
  The channel source now keeps a post's links (the preview turns every address into one). Posts stored earlier have no
  such list and go to the worker as before.

**Inbox**
* **«💾 Запомнить ответ»** appears after the owner fills a placeholder and writes the answer to `kb/answers.yaml`, for
  letters and forms alike. It is offered only for a topic the policy answers from that file: never for salary while it is
  `ask`, visa, interview times or an offer. Nothing is kept without the tap.
* **Recurring calendar events** are busy every time they happen: RRULE by day, week, month or year with INTERVAL,
  COUNT, UNTIL, BYDAY, BYMONTHDAY, EXDATE and moved occurrences. A rule outside that keeps its first occurrence, as
  before. An invitation is still taken at its first occurrence.

**Self-check**
* **One LLM ping a day per provider** that is on and has a key, not one for the whole chain, which hid a dead provider
  behind the next one. A provider is reported after two failures in a row; our own quota or cooldown is neither a failure
  nor a success. When nobody answers there is one alert, not one per provider.

## Consequences
* The daily pings cost one short request per provider.
* The first `selfcheck` after the update pings every provider again.
* The pause reads the events of the last 14 days each time applications are scheduled.
