# 0034. Answering employers' screening bots in hh chats

Date: 2026-12-05 · Status: accepted by the owner (phase 1 implemented) · Amends ADR 0023 for bots only

## Context
* On hh.kz many employers reply to a response with a **chat bot**: a fixed list of screening questions
  ("How many years of C++?", "Ready for the office in Almaty?", "Expected salary?"). These are questions
  on a form, asked one at a time in chat.
* The owner does not want to keep these conversations alive by hand.
* ADR 0023 says code never sends a message: every reply is a draft the owner sends. This applies to
  people. A screening bot is not a person: it is a form.

## Proposal
* **Read.** The laptop worker reads the hh chats (`/applicant/negotiations`) in the logged-in hh
  profile, in the same browser session it uses for responses.
* **Who is a bot.** A message counts as a bot's only when hh marks it as automatic, or when the
  employer's message is a fixed question with answer buttons. Anything else is a person, and ADR 0023
  stays as it is: a draft, the owner sends it.
* **Answering a bot.** The question is answered by the same rules as an application form question:
  1. the rules in `services/derive.py`;
  2. the owner's saved answers in `kb/answers.yaml`;
  3. the KB facts through the truth gate.
* **Sensitive topics are never answered automatically.** Salary, notice, start date, visa,
  references and interview times follow `policy.yaml: sensitive_answers`, as in forms (salary uses
  `salary_rule`). Anything unknown goes to `/questions`, and the chat waits.
* **At most once.** Each answer reserves `hhchat:<chat id>:<question hash>` in `side_effects` before it
  is sent, and checks the pause flag. A send whose outcome is unknown is never repeated.
* **Limits.** At most N answers per chat per day (`policy.yaml: hh_bot_answers_per_day`, 10 by default).
  A chat that turns into a person's message stops the automatic answers in it for good.
* **Switch.** `policy.yaml: autonomy.hh_bot_chat` (`L2` = answer bots; `L1` = drafts only, the default
  until the owner switches it on).

## Consequences
* The first code path that sends text on the owner's behalf, so it is narrow: bots only, only answers
  the KB already holds, logged as events, and off by default.
* Needs the hh chat reader (a TODO item).

## Phases
* **Phase 1 (implemented).** The worker reads the hh chats that have unread messages (`hh.chats`, with each
  hh scan). It reads at most 10 a run and skips hh's own chats, which have no vacancy. Employer messages
  enter the inbox as channel `hh`: triage, funnel moves (a rejection closes the application), and a reply
  draft. An approved reply comes back as text with the chat link, and the owner pastes and sends it.
  The selectors were checked live on 2026-12-05.
* **Phase 2 (not yet).** Automatic answers to bots. None of the owner's chats had a screening bot on
  2026-12-05, so how a bot looks on hh is not known yet. It is built against the first live example,
  behind `autonomy.hh_bot_chat`.
