# 0042. An aggregator's job opens on the employer's own board when the public API has it

Date: 2026-12-14 · Status: asked for by the owner («сразу парсить эти глубинные ссылки») · Applies CLAUDE.md «No
bypassing defences»

## Context
* himalayas answers the worker's browser with Cloudflare's «verify you are not a bot» page (checked 2026-12-14), and
  18 applications in a row got 403 on 2026-12-11. jobicy shows the employer's link only after a sign-in, or after a
  human check for guests; 16 applications ended on its sign-in page.
* himalayas' public API gives only its own page as the application link.
* Many of those employers keep their jobs on Greenhouse, Lever or Ashby, whose job-board APIs are public and meant to be
  read (the sources `greenhouse`, `lever`, `ashby` already use them). On 45 waiting jobs a job with the same title was
  found for 17; the description overlap was 0.78–1.0 for the same job and 0.3 for a namesake company's job.

## Decision
* When a new posting of `himalayas` or `jobicy` passes the prefilter and the dedupe, the collector asks those three APIs
  for boards named after the aggregator's company slug or the company. A job with the same title whose text holds at
  least half of the listing's words is the same job: the job's URL becomes that board's application page (Greenhouse:
  the embed form), the listing URL is kept in `data.listing_url`. A listing under 30 words is not compared.
* A resolved page that is already another job's URL makes the new posting a duplicate.
* A board host that refuses (robots, 403, 429) is not asked again in that run. Nothing is read from the aggregator's
  own pages.
* `sources.yaml: <source>.params.deep_link: false` turns it off.

## Consequences
* Those jobs go through the platform appliers (greenhouse, lever, ashby), which work better than the generic one.
* The rest keep the aggregator's page: himalayas refuses the robot, so they end as deferred or for the owner.
* A wrong match would send an application to the wrong job: title and text both have to agree.
