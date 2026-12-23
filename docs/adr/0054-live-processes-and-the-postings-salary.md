# 0054. Live processes are protected, replies are due the same day, and the posting's salary is the answer

Date: 2026-12-23 · Status: accepted

## Context
The owner reviewed what jobpipe had sent (2026-12-23):
* `salary_rule` (2026-12-05) wrote the floor into every form outside Kazakhstan, also where the posting published its
  own, lower range.
* Companies that had already invited the owner went on receiving cold applications.
* Trading firms often hire through recruiters, and a recruiter cannot introduce somebody who has already applied.
* Invitations went cold: a reply card is sent once, and a missed card was never mentioned again.

## Decision
* **Salary.** With a published range the answer is its upper bound, in the posting's currency and period. The floor is
  used only when the posting names no salary. A text that does not say one clear amount ("€10k", two
  currencies, an hourly rate) is asked. A bare «$» is called USD only for a job in the US. A question about the
  current or previous salary never gets this number: it is the owner's saved answer or a question.
* **Live processes.** A screening, interview or offer puts the company into `protected.yaml` (`active_process`, 60 days);
  so does an invitation whose sender's domain is the name of a company we applied to or shortlisted. Checked after every
  inbox run and before every tailor run. Applications chosen by the threshold there and not sent yet are withdrawn;
  those the owner took into work still ask the owner. `/unprotect` wins until the process moves again.
  When an entry's `until` passes, its jobs are no longer marked protected.
* **Replies.** Once a day, from 17:00 local time, one message lists everybody whose draft still waits: people first,
  then no-reply senders, the last 14 days. An answer or a tap takes a conversation off the list.
* `config.example/protected.yaml` gains more trading firms; `/protect` takes several names separated by «;».

## Consequences
* An existing `protected.yaml` is the owner's file and is not changed by a deploy, except by live processes. New
  names from the example have to be added with `/protect`.
* More applications wait in `/questions` because their salary text is unclear.
* A process that lives only in a place jobpipe does not read (a personal Telegram chat, a phone call) is still invisible:
  `/protect` is the way to say so. The same goes for hh chats while the worker is signed out of hh.
* A wrong triage («invite») costs up to 60 days of silence at one company; the owner is told and can undo it.
