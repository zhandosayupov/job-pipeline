# 0032. Form questions go to the LLM in batches first; the worker reads pages like a person

Date: 2026-12-05 · Status: accepted · Extends ADR 0016, 0030

## Context
The owner was asked the same question over and over in other words, although the KB already held
the answer. Other problems seen in live runs:
* hh responses counted as sent while the popup (resume choice, letter) was still open;
* cookie banners appeared after the first check and covered the form;
* closed or 404 postings produced failure messages;
* sign-in pages were reported as form errors.

## Decision
* **Batch pass over form questions.** `questions.auto_answer()` sends up to 15 open questions to the
  LLM in one call (`form_answer_batch`), with the owner's saved answers and the KB facts. It runs at the
  start of every `run apply`, and the owner hears only about what it leaves. For each question:
  * **Saved:** the question is the same as a saved answer N. The owner's text is reused verbatim. This
    is the only way a sensitive topic (salary, notice, start date, visa, citizenship, references,
    interviews) can be answered.
  * **Facts:** a non-sensitive question answered from the facts. The model must name the fact ids it
    used. Free text must pass the truth gate; a choice must be one of the form's options.
  * **Unknown:** anything else waits for the owner. A failed LLM call leaves the question for the
    next run.
  * Accepted answers are saved to `kb/answers.yaml` like the owner's own, and the waiting
    applications are filled again.
* **Two queues.** `/todo` lists unprotected jobs; `/protected` lists protected ones. The «🛡 Protect»
  button is removed; `/protect` and `/unprotect` stay.
* **Page checks (`worker/sitecheck.py`).** The worker reads a page like a person:
  * **Gone posting:** HTTP 400/404/410, a dead domain, or text such as "no longer available" or
    «вакансия в архиве». The application is withdrawn and the job closed, with no message.
  * **Sign-in wall:** the application waits and is retried every 6 h, 4 times at most. The owner gets
    one message per site per day.
  * **Refusals:** 403/429 and captchas are still a stop and a message (ADR 0012).
  * **Cookie banners:** declined again before scan, fill and submit. Reject or "necessary only" comes
    first, then the banner's settings saved as they are. "Accept all" is never pressed.
  * **Confirmation:** comes from visible text or a done-marker element only. Text in scripts does
    not count (hh ships «Резюме доставлено» in its translation bundle).
* **hh response popup.** The worker:
  * picks the resume that matches the job title best;
  * when hh warns that the resume is hidden from employers, takes the next one; the visibility of a
    resume is never changed;
  * fills the tailored letter;
  * sends with the popup's own button.
  
  A popup that stays open, every resume hidden, a sign-in page, or the employer's test questions mean
  nothing went out.
* **Pinned dashboard.** A new pinned message is posted only when the old one is gone.
  "Message is not modified", a rate limit or a network error keeps the same message. Labeling runs
  send no message; the dashboard shows the queue.

## Consequences
* There are fewer questions for the owner. Every automatic answer is the owner's own words or a fact
  from the KB.
* The hh selectors for the popup were read on the live site on 2026-12-05. The letter field's selector
  and the test-question markers were not seen live: a miss means no letter, or a stop before sending,
  never a false "sent".
