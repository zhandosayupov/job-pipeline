# 0030. Form questions the knowledge base cannot answer are asked once

Date: 2026-12-01 · Status: accepted · Extends ADR 0016

## Decision
* A required form question with no answer in `kb/answers.yaml` becomes a row in `questions`. It
  gets one Telegram card, however many applications ask it.
  * Salary (`compensation`) is not asked here: it stays per application, as policy.yaml says.
  * Optional questions are not asked.
* The owner answers on the card:
  * with a button (one per option of a list or buttons question, up to 8);
  * with a text message (`✍️ Ответить текстом`);
  * or declines (`🚫 Не отвечать`), and those applications stay with the owner.
* The answer is the owner's own words and is used verbatim; the truth gate does not apply.
* It is appended to `kb/answers.yaml` as `topic: form` under a pattern made from the question.
  * Whitespace in the pattern is tolerant, and the company name is replaced by `.+`, so "Have you
    interviewed at Anthropic before?" also answers the same question from the next company.
  * A comment line records the question as first asked.
  * If the file no longer loads after the append, it is restored.
* `answer_for()` now picks the most specific matching pattern (the longest one), so an answer to an
  exact question beats a broad pattern such as `relocat`.
* Applications parked in `awaiting_approval` on that question go back to `ready` and are filled
  again by the next apply run.
* «Legal Name» and «Country» are filled from the profile (name; the country part of `location`).
