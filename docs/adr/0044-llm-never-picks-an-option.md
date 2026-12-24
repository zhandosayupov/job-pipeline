# 0044. The LLM never picks a form option on its own

Date: 2026-12-14 · Status: accepted by the owner (asked to fix the old errors) · Amends ADR 0032

## Context
* The batch pass (ADR 0032) let the LLM choose an option of a select or a checkbox from the facts, or «the option a
  saved answer means». The truth gate reads free text only, so nothing checked the choice, and what passed was saved
  to `kb/answers.yaml` as if the owner had answered, then typed into later forms.
* Saved this way and not backed by any fact: citizenship or residency of a sanctioned country (never sent), needing
  sponsorship to work in the country of residence, «4 to 6 years» of remote work, on-site days in a city the owner
  did not name, workflow-tool experience that another saved answer denies, high-school percentiles.

## Decision
* A choice comes from the owner or from a rule (`services.derive`, ADR 0033). The LLM may only repeat the owner's
  saved answer to **the same question**: at least 80 % of the new question's words and every name in it are in the
  saved one.
* Saved answers on notice period, start date, relocation, reason for leaving and references are the owner's own words
  and may answer a rephrased question typed into a text field. Visa and citizenship are never matched by the LLM.
* Text written from facts must cite them, pass the truth gate and be at least four words long: a bare «Yes» or
  «3 years» cannot be checked. Number fields are never answered from facts.
* Answers already saved that no fact backs are moved to `kb/answers.review.yaml`, which is not loaded.

## Consequences
* More questions reach the owner, once each. That is the price of «generated text never adds a fact».
