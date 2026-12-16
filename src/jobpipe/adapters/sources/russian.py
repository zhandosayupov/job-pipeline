"""Russian-language job boards (S8): Habr Career (HTML page with its own JSON state) and hh.kz / hh.ru
through hh's official public API.

* Habr Career: the search page embeds its results as JSON (`data-ssr-state`), so no HTML scraping.
  Only the salary the employer published is kept; Habr's "predicted salary" is an estimate and is
  ignored (unknown stays null).
* hh: `api.hh.ru/vacancies` needs no login, but hh requires an `HH-User-Agent` header with a real
  contact address (an example address is rejected). Set `params.contact` in sources.yaml to your
  app name and e-mail, e.g. "jobpipe/0.1 (you@yourmail)"; without it the source reports an error.
  hh may refuse data-centre IPs with 403: that stops the source, nothing is worked around.
"""
from __future__ import annotations

import json
import re

from ...domain.job import Posting
from ...services.text import html_to_text
from ..http import FetchError, Http
from .base import FetchOutcome, SourceContext, iso_utc

_STATE = re.compile(r'<script[^>]*type="application/json"[^>]*data-ssr-state[^>]*>(.*?)</script>|'
                    r'<script[^>]*data-ssr-state[^>]*type="application/json"[^>]*>(.*?)</script>', re.S)
HH_AREAS = {"kz": 40, "ru": 113, "by": 16, "uz": 97}


def _salary(s: dict | None) -> str | None:
    if not s or (s.get("from") is None and s.get("to") is None):
        return None
    lo, hi = s.get("from"), s.get("to")
    rng = f"{lo}–{hi}" if lo and hi else (f"от {lo}" if lo else f"до {hi}")
    return f"{rng} {s.get('currency') or ''}".strip()


class HabrCareer:
    name = "habr"
    kind = "aggregator"
    url = "https://career.habr.com/vacancies"

    def fetch(self, http: Http, ctx: SourceContext) -> FetchOutcome:
        out = FetchOutcome(sink=ctx.sink)
        for q in ctx.params.get("queries", ["c++"]):

            def unit(q=q):
                for page in range(1, int(ctx.params.get("max_pages", 2)) + 1):
                    html = http.get_text(self.url, {"q": q, "type": "all", "page": page})
                    m = _STATE.search(html)
                    if not m:
                        raise FetchError("habr: no JSON state in the page (layout changed?)")
                    v = json.loads(m.group(1) or m.group(2)).get("vacancies") or {}
                    for j in v.get("list", []):
                        locs = [x.get("title") for x in j.get("locations") or [] if x.get("title")]
                        skills = [x.get("title") for x in j.get("skills") or [] if x.get("title")]
                        divs = [x.get("title") for x in j.get("divisions") or [] if x.get("title")]
                        out.postings.append(Posting(
                            source=self.name, kind="aggregator", source_job_id=str(j["id"]),
                            company=(j.get("company") or {}).get("title") or "", title=j.get("title") or "",
                            url="https://career.habr.com" + (j.get("href") or f"/vacancies/{j['id']}"),
                            description="; ".join(divs + skills) or (j.get("title") or ""),
                            location=", ".join(locs) or None, country=None,
                            remote="удалённо" if j.get("remoteWork") else None,
                            posted_at=iso_utc((j.get("publishedDate") or {}).get("date")),
                            salary_text=_salary(j.get("salary")),
                            extra={"skills": skills, "qualification": (j.get("salaryQualification") or {}).get("title")
                                   if isinstance(j.get("salaryQualification"), dict) else None}))
                    meta = v.get("meta") or {}
                    if page >= int(meta.get("totalPages") or 1):
                        break

            out.run_unit(f"q={q}", unit)
        return out


_HH_STATE = re.compile(r'<template[^>]*id="HH-Lux-InitialState"[^>]*>(.*?)</template>', re.S)
_HH_COUNTRY = {"kz": "KZ", "ru": "RU", "by": "BY", "uz": "UZ"}


def hh_search_urls(params: dict) -> list[str]:
    """Search pages the laptop worker opens in its logged-in browser (the API refuses the VM's IP)."""
    from urllib.parse import urlencode

    urls = []
    for area in params.get("areas", ["kz"]):
        host = "hh.ru" if area == "ru" else "hh.kz"
        for q in params.get("queries", ["c++"]):
            for page in range(int(params.get("max_pages", 2))):
                query = {"text": q, "area": HH_AREAS.get(area, area), "order_by": "publication_time",
                         "items_on_page": 50, "page": page}
                if params.get("period_days"):
                    query["search_period"] = params["period_days"]
                urls.append(f"https://{host}/search/vacancy?{urlencode(query)}")
    return urls


def _first(d: dict, *keys):
    for k in keys:
        v = d.get(k)
        if v not in (None, "", {}, []):
            return v
    return None


def parse_hh_search(html: str, url: str = "") -> list[Posting]:
    """Vacancies from an hh search page: the page carries its state as JSON in
    <template id="HH-Lux-InitialState">. Raises FetchError when the layout is not recognised."""
    m = _HH_STATE.search(html)
    if not m:
        raise FetchError("hh: no HH-Lux-InitialState in the page (layout changed, captcha or login page?)")
    import html as htmllib

    state = json.loads(htmllib.unescape(m.group(1)))
    res = state.get("vacancySearchResult") or {}
    if "vacancies" not in res:
        raise FetchError("hh: no vacancySearchResult.vacancies in the page state")
    area = "ru" if "//hh.ru" in url else "kz"
    out = []
    for v in res.get("vacancies") or []:
        vid = _first(v, "vacancyId", "id")
        if vid is None:
            continue
        comp = v.get("company") or {}
        c = v.get("compensation") or {}
        salary = None
        if not c.get("noCompensation") and (c.get("from") or c.get("to")):
            salary = _salary({"from": c.get("from"), "to": c.get("to"),
                              "currency": c.get("currencyCode") or c.get("currency")})
        snip = v.get("snippet") or {}
        desc = html_to_text(" ".join(str(x) for x in (snip.get("req"), snip.get("resp"), snip.get("requirement"),
                                                      snip.get("responsibility")) if x))
        pub = v.get("publicationTime")
        pub = pub.get("$") if isinstance(pub, dict) else pub
        ws = v.get("workSchedule")
        sched = v.get("@workSchedule") or (ws.get("id") if isinstance(ws, dict) else ws)
        formats = [str(x.get("@workFormat") if isinstance(x, dict) else x) for x in v.get("workFormats") or []]
        remote = "удалённо" if sched == "remote" or "REMOTE" in formats else None
        link = (v.get("links") or {}).get("desktop") or f"https://{'hh.ru' if area == 'ru' else 'hh.kz'}/vacancy/{vid}"
        out.append(Posting(
            source="hh", kind="aggregator", source_job_id=str(vid),
            company=_first(comp, "visibleName", "name") or "", title=v.get("name") or "",
            url=link.split("?")[0], description=desc or (v.get("name") or ""),
            location=(v.get("area") or {}).get("name"), country=_HH_COUNTRY.get(area), remote=remote,
            posted_at=iso_utc(pub) if pub else None, salary_text=salary,
            extra={"schedule": sched, "via": "worker"}))
    return out


class HeadHunter:
    name = "hh"
    kind = "aggregator"
    url = "https://api.hh.ru/vacancies"

    def fetch(self, http: Http, ctx: SourceContext) -> FetchOutcome:
        out = FetchOutcome(sink=ctx.sink)
        contact = ctx.params.get("contact")
        if not contact:
            out.errors.append("hh: set params.contact (\"app/1.0 (your e-mail)\"): hh requires HH-User-Agent")
            return out
        headers = {"HH-User-Agent": contact}
        for area in ctx.params.get("areas", ["kz"]):
            for q in ctx.params.get("queries", ["c++"]):

                def unit(area=area, q=q):
                    params = {"text": q, "area": HH_AREAS.get(area, area), "per_page": ctx.params.get("per_page", 50),
                              "page": 0, "order_by": "publication_time"}
                    if ctx.params.get("period_days"):
                        params["period"] = ctx.params["period_days"]
                    items = []
                    for page in range(int(ctx.params.get("max_pages", 3))):     # newest first (PR #11 review)
                        data = http.get_json(self.url, {**params, "page": page}, headers=headers)
                        items += data.get("items", [])
                        if page + 1 >= int(data.get("pages") or 1):
                            break
                    for j in items:
                        snip = j.get("snippet") or {}
                        area_name = (j.get("area") or {}).get("name")
                        sched = (j.get("schedule") or {}).get("id")
                        out.postings.append(Posting(
                            source=self.name, kind="aggregator", source_job_id=str(j["id"]),
                            company=(j.get("employer") or {}).get("name") or "", title=j.get("name") or "",
                            url=j.get("alternate_url") or f"https://hh.kz/vacancy/{j['id']}",
                            description=html_to_text(" ".join(x for x in (snip.get("requirement"),
                                                                             snip.get("responsibility")) if x))
                            or (j.get("name") or ""),
                            location=area_name, country={"kz": "KZ", "ru": "RU", "by": "BY", "uz": "UZ"}.get(area),
                            remote="удалённо" if sched == "remote" else None,
                            posted_at=iso_utc(j.get("published_at")), salary_text=_salary(j.get("salary")),
                            extra={"experience": (j.get("experience") or {}).get("name"), "schedule": sched}))

                out.run_unit(f"{area}:q={q}", unit)
        return out
