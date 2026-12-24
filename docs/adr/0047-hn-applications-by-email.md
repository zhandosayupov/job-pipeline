# 0047. Hacker News applications: the post's own link, or an e-mail the pipeline sends itself

Date: 2026-12-16 · Status: decided by the owner («а письма отправляй сам») · Supersedes, for applications only, the
«code never sends mail» of ADR 0010 and ADR 0023; replies to people stay drafts

## Context
A «Who is hiring» comment asks either for a form (Ashby, Greenhouse, Lever, the company's page) or for an e-mail with a
CV. The worker opened the comment itself and looked for a form there.

## Decision
* `hn_apply.apply_target()` reads the comment: an ATS link, or a link in an «apply» paragraph, becomes the job's URL
  (`data.listing_url` keeps the comment). Otherwise a single address on a line about applying is kept.
* An application by e-mail goes through `decide_apply()` with platform `email` (pause, protected, truth gate, similar
  role, daily cap). On SUBMIT the VM's queue (`apply.email`) sends the tailored CV and the truth-gated letter through
  Gmail SMTP with the existing app password.
* **A post that asks for more than a CV** (a subject line, answers, a sample) is never sent automatically: the owner
  gets a card.
* At most once: the application's submit key, and one key per address. A failure while sending is `unknown` and is
  never retried.
* `policy.yaml: apply_platforms` without `email` turns sending off.

## Consequences
Letters leave in the owner's name without a look and cannot be taken back. The parser is heuristic: what it is unsure
of becomes a card or stays as before. Jobs collected earlier have no address until they are re-read.
