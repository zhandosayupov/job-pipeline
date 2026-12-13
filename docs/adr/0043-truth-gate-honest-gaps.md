# 0043. The truth gate lets an honest gap list, the job's own name and a restated factor through

Date: 2026-12-14 · Status: accepted by the owner (asked to fix the old errors) · Amends the gate of spec §2.1; its
rule stands: generated text never adds a fact

## Context
* 23 drafts sat blocked for days. 21 of the letters claimed nothing: the gate flagged «I have not used Kubernetes or
  major cloud providers like AWS, Azure, or GCP in production yet» (the gap rule reached three words past the
  negation), «я не использовал FastAPI», «the role at Grafana Labs», «позицию Junior Go Developer», «a Go-centric
  team», and «в 4,5 раза» against a fact saying «4.5x».

## Decision
* A gap covers its list: after the gap phrase, technologies and names joined by commas and «or», and a few filler
  words. A verb, «but», «instead», «because» or the owner speaking again ends it. The old short rule (up to three
  words) no longer crosses a comma, a «but» or a new clause.
* The company's name is not read as a technology. The job title is exempt only when the sentence names the job
  («the … role», «позицию …»); «as a Go developer» stays a claim. «a …-centric team» is the employer's when the posting
  names that technology.
* Every mention of a technology is checked, not only the first. «раз», «times» and «x» are one unit.
* A letter talking about its own input («в предоставленных фактах нет…») is never sent.

## Consequences
* On the 23 blocked letters: 21 pass, 2 stay blocked (a letter that says the owner cannot vouch for the role, and one
  quoting its own prompt). Both are written again.
