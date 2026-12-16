# 0046. arbeitnow's «Apply» redirect is read at collect time

Date: 2026-12-16 · Status: asked for by the owner («надо сразу при парсинге забирать эти ссылки») · Extends ADR 0042

## Context
Most arbeitnow jobs are applied to on the employer's side: `<listing>/apply` answers 302 to Lever, Ashby, Greenhouse
or Recruitee; the rest have a form on arbeitnow. The worker followed the link in the browser, where that hop sometimes
hung until the 30 s timeout while the employer's page itself loaded in under a second.

## Decision
For a new arbeitnow posting that passed the prefilter and the dedupe, the collector asks for that one redirect (no
following; robots, pacing and refusals as for any source; a 401/403/429 stops asking for the run). A target on
Greenhouse, Lever, Ashby or Recruitee becomes the job's URL, tracking parameters removed, and the listing URL is kept
in `data.listing_url`. Anything else keeps the listing URL. `sources.yaml: arbeitnow.params.deep_link: false` turns it
off.

## Consequences
One more request per kept arbeitnow job. Those jobs go to the platform appliers, and the protected pool sees the
employer's host. Jobs collected earlier keep their arbeitnow URL.
