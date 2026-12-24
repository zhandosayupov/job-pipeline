# 0058. Without a salary in the posting, the answer depends on the country

Date: 2026-12-24 · Status: accepted · Extends ADR 0054

## Context
A posting without a salary got one floor in USD, whatever the country (ADR 0054). That floor is about the middle of what
postings in the US publish, and far above what they publish in most of Europe.

## Decision
`policy.yaml: salary_by_country` maps a country to the owner's answer, sent as written: `DE: "90,000 EUR per year"`.
* The posting's own range still comes first, and a text that cannot be read is still asked.
* A country in `salary_market_countries` is still asked. A country that is not listed, or not known, gets the floor.
* Empty by default. The amounts are the owner's, in their config; the repository holds only a made-up example.
* A number field keeps its checks: an amount is not typed where the form asks for another currency.
