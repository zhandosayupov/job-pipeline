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

## Update (2026-12-13): the resume chooser is a dropdown, and an empty list is not «every resume is hidden»
* The hh bullets above were written against an assumed markup: a radio group named `resumeId`. hh's popup has no
  such radios. The chosen resume is a card; a click opens a dropdown of `label[role=option]` entries (each with a
  radio that has no name), and the visibility warning is always in the page, collapsed to height 0 until the chosen
  resume is hidden from the employer. The code found no radios, tried no resume and said «every resume is hidden» on
  every hh response from 2026-12-05 to 12-13 (eight on 12-13 alone), which sent the owner to hh's settings. The
  resumes were visible all along: checked live on 12-13, none of them shows the warning for the employer in
  question.
* The worker now opens the dropdown, takes the resume whose title shares the most words with the job (page order on
  a tie), reads the card back to be sure the choice took (it never sends with another resume) and checks the
  warning; a hidden resume is replaced by the next one. A form with no resume card, and a choice that did not take,
  are errors of their own: «every resume is hidden» is said only after every resume was tried and showed the warning.
* The markup is recorded in `tests/fixtures/hh/response_form.html`, and `tests/test_hh_form.py` holds the selectors
  of `config.example/appliers.yaml` to it. The fake page of the apply tests had been built from the same assumption
  and could not have caught this: a platform's markup is recorded before a selector is written (a read-only look
  with every non-GET request aborted is enough), and the first look is at the real page, not at the error text.
