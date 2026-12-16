"""The employer's own application page for an aggregator's job (ADR 0042).

himalayas shows the worker's browser a Cloudflare check, and jobicy hides the employer's link behind a
sign-in and a human check; neither is bypassed. Many of those companies keep their jobs on a public
Greenhouse, Lever or Ashby board whose API is meant to be read. A job there with the same title and
mostly the same words is the same job: its application page is where the worker goes instead.
"""
from __future__ import annotations

import logging
import re
from html import unescape
from urllib.parse import parse_qsl, urlencode, urlsplit, urlunsplit

from ..adapters.http import Blocked, FetchError, Http

log = logging.getLogger("jobpipe.deeplink")

# Sources whose own pages the worker cannot apply through.
SOURCES = frozenset({"himalayas", "jobicy"})
# Of the listing's words (4+ letters), at least this share must be in the board's posting. Seen on 45 real
# jobs (2026-12-14): the same job scored 0.78-1.0, a namesake company's job 0.3.
SAME_JOB = 0.5
MIN_WORDS = 30                  # a shorter listing cannot be compared: no guess

BOARDS = {
    "greenhouse": ("https://boards-api.greenhouse.io/v1/boards/{slug}/jobs", {"content": "true"}),
    "lever": ("https://api.lever.co/v0/postings/{slug}", {"mode": "json"}),
    "ashby": ("https://api.ashbyhq.com/posting-api/job-board/{slug}", None),
}


def _norm(text: str) -> str:
    return " ".join(re.sub(r"[^\w+#]+", " ", unescape(text or "").casefold()).split())


def _words(text: str) -> set[str]:
    return set(re.findall(r"[^\W\d_]{4,}", re.sub(r"<[^>]+>", " ", unescape(unescape(text or ""))).casefold()))


def board_slugs(company: str, listing_url: str) -> list[str]:
    """The board names a company is likely to use: the aggregator's own slug, then the company's name."""
    m = re.search(r"/companies/([\w-]+)/", listing_url or "")
    name = _norm(company)
    slugs = [m.group(1) if m else "", m.group(1).replace("-", "") if m else "",
             name.replace(" ", ""), name.replace(" ", "-")]
    return [s for s in dict.fromkeys(slugs) if re.fullmatch(r"[a-z0-9][a-z0-9_-]+", s)]


def _jobs(kind: str, slug: str, data) -> list[tuple[str, str, str]]:
    """(title, application page, text) of every job on a board's API answer."""
    if kind == "greenhouse":
        # The embed form: boards with their own careers site redirect /<board>/jobs/<id> away from the form.
        return [(j.get("title") or "", f"https://job-boards.greenhouse.io/embed/job_app?for={slug}&token={j['id']}",
                 j.get("content") or "") for j in (data or {}).get("jobs", []) if str(j.get("id", "")).isdigit()]
    if kind == "lever":
        out = []
        for j in data or []:
            lists = " ".join(f"{x.get('text', '')} {x.get('content', '')}" for x in j.get("lists") or [])
            text = " ".join(filter(None, [j.get("descriptionPlain"), lists, j.get("additionalPlain")]))
            out.append((j.get("text") or "", j.get("applyUrl") or j.get("hostedUrl") or "", text))
        return out
    return [(j.get("title") or "", j.get("applyUrl") or j.get("jobUrl") or "",
             j.get("descriptionPlain") or j.get("descriptionHtml") or "")
            for j in (data or {}).get("jobs", []) if j.get("isListed") is not False]


def pick(title: str, description: str, jobs: list[tuple[str, str, str]]) -> str | None:
    """The application page of the board's job that is the listing: same title, mostly the same words."""
    mine = _words(description)
    if len(mine) < MIN_WORDS:
        return None
    best, url = 0.0, None
    for other_title, other_url, text in jobs:
        if _norm(other_title) != _norm(title) or not other_url.startswith("https://"):
            continue
        share = len(mine & _words(text)) / len(mine)
        if share > best:
            best, url = share, other_url
    return url if best >= SAME_JOB else None


# Where arbeitnow's «Apply» may send us: hosts whose application form the worker knows. Anywhere else (a company's own
# careers page) the listing URL is kept and the worker follows its link as before.
ATS_HOSTS = ("greenhouse.io", "lever.co", "ashbyhq.com", "recruitee.com")
_TRACKING = re.compile(r"^(utm_\w+|source|ref)$")


def is_arbeitnow(url: str) -> bool:
    return bool(re.match(r"https://www\.arbeitnow\.[a-z.]+/jobs/companies/", url or ""))


def employer_link(http: Http, listing_url: str, cache: dict) -> str | None:
    """arbeitnow's own «Apply» link (`<listing>/apply`) redirects to the employer's form for most jobs; the rest are
    filled on arbeitnow itself. Read at collect time (ADR 0046): in the worker's browser that hop hung for 30 s."""
    if not is_arbeitnow(listing_url) or cache.get(("refused", "arbeitnow")):
        return None
    try:
        target = http.redirect_target(listing_url.split("?")[0].rstrip("/") + "/apply")
    except Blocked as e:
        log.warning("deeplink: arbeitnow refused (%s)", str(e)[:120])
        cache[("refused", "arbeitnow")] = True
        return None
    except FetchError:
        return None
    parts = urlsplit(target or "")
    host = (parts.hostname or "").lower()
    if parts.scheme != "https" or not any(host == h or host.endswith("." + h) for h in ATS_HOSTS):
        return None
    query = urlencode([(k, v) for k, v in parse_qsl(parts.query) if not _TRACKING.match(k)])
    return urlunsplit((parts.scheme, parts.netloc, parts.path, query, ""))


def find(http: Http, company: str, title: str, description: str, listing_url: str,
         cache: dict) -> str | None:
    """The employer's application page for a listing, or None. `cache` keeps each board's answer (and a
    host that refused us) for the run, so a company with ten listings is asked once."""
    if len(_words(description)) < MIN_WORDS:
        return None
    for slug in board_slugs(company, listing_url):
        for kind, (template, params) in BOARDS.items():
            if cache.get(("refused", kind)):
                continue
            key = (kind, slug)
            if key not in cache:
                try:
                    cache[key] = _jobs(kind, slug, http.get_json(template.format(slug=slug), params))
                except Blocked as e:            # robots, 403, 429: that board host is left alone this run
                    log.warning("deeplink: %s refused (%s)", kind, str(e)[:120])
                    cache[("refused", kind)], cache[key] = True, []
                except (FetchError, ValueError, KeyError, TypeError, AttributeError):
                    cache[key] = []             # no such board, or not the answer we know
            url = pick(title, description, cache[key])
            if url:
                return url
    return None
