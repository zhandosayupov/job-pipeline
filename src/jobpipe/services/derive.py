"""Form questions settled by rule from the KB and the posting, without an LLM and without a new claim
(ADR 0033). Used by the batch pass before the LLM; what is settled is saved like the owner's answer.

  demographics   gender, orientation, ethnicity, disability, veteran: the "prefer not to say" option
  worked at X    "No" unless X is one of the owner's employers (then the owner is asked)
  consent        "I agree / I acknowledge / the information is true": the affirmative option
  sanctions      residence in Cuba, Iran, North Korea, Syria, Crimea: from the profile's location
  EU/UK right    from policy.work_authorized_countries (none of them is in the EU/UK: "No")
  country/city   from profile.location; a list without the country takes "Other"
  employer       the current (or latest) job in the KB
  years          the KB's whole years of work, onto the form's buckets
  heard from     the posting's source: LinkedIn for LinkedIn alerts, else the company's site, else Other
  experience     only with policy.absent_experience == "no": a skill the KB lacks is "No"/"None"
"""
from __future__ import annotations

import re

_DECLINE = re.compile(r"don.?t wish|do not wish|prefer not|decline|not to (?:say|answer|disclose|self)|"
                      r"choose not|rather not|не хочу", re.I)
_DEMOGRAPHIC = re.compile(r"gender|sexual orientation|ethnic|race\b|racial|disabilit|veteran|transgender|"
                          r"military|pronoun|hispanic|latin", re.I)
_WORKED_AT = re.compile(r"(?:worked|been employed|employed)\s+(?:at|for|by|with)\s+(.+?)(?:\s+(?:before|in the past|"
                        r"previously|as an?|in a)\b|[?(,]|$)|previously worked (?:at|for) (.+?)(?:[?(,]|$)", re.I)
_CONSENT = re.compile(r"^(?:i agree|i acknowledge|i consent|i confirm|i have read|acknowledge)|"
                      r"(?:confirm|certify) that (?:the|all) information .*(?:true|accurate|complete)|"
                      r"have read and understand|by (?:selecting|checking|clicking) .*(?:agree|consent)|"
                      # a privacy notice's own acknowledgement box: "Accept GDPR Notice", "Capco Job Candidate
                      # Privacy Notice Acknowledgement" (the owner ticked these by hand every time, 2026-12-11)
                      r"(?:privacy|gdpr|data[- ]protection) (?:notice|policy|statement)(?: acknowledg\w+)?$", re.I)
_MARKETING = re.compile(r"consent to receiv\w* (?:sms|text|whatsapp|marketing|promotional)|"
                        r"(?:sms|whatsapp) (?:messages|updates)", re.I)
_SANCTIONS = re.compile(r"cuba|iran|north korea|syria|crimea|donetsk|luhansk", re.I)
_EU_RIGHT = re.compile(r"right to (?:reside|live|work).*(?:european union|\beu\b|\buk\b|united kingdom)", re.I)
_COUNTRY = re.compile(r"(?:which|what|select the) country|country (?:are you|where you|of residence)|"
                      r"currently (?:based|located|live)|current location|where do you live", re.I)
_EMPLOYER = re.compile(r"(?:current|most recent|present|previous|current or previous|current or most recent) "
                       r"(?:company|employer)|name of your (?:current|most recent|previous)", re.I)
# "What is your current or previous job title?" (Stripe, 2026-12-07: an LLM sentence was saved instead)
_TITLE = re.compile(r"(?:current|most recent|previous|current or previous) (?:job )?title", re.I)
# "If located in the US, in what city and state do you reside?": not in the US -> not applicable
_US_ONLY = re.compile(r"^if (?:you are |you're )?(?:located|based|residing|living) in the (?:us|u\.s\.|united states)",
                      re.I)
_YEARS = re.compile(r"how many years|years of (?:experience|professional)", re.I)
_HEARD = re.compile(r"how did you (?:hear|find|first hear|initially hear|learn)|application route|"
                    r"where did you (?:hear|find)|source of application|question_\d+\[\]", re.I)
_EXPERIENCE = re.compile(r"^(?:do you have|have you (?:ever )?(?:used|worked with|built|owned|managed|run|"
                         r"personally|been)|which best describes your experience|rate your)", re.I)
_NEGATIVE = re.compile(r"^(?:no\b|none\b|i haven.?t|i have not|neither|never)", re.I)
_YES = re.compile(r"^(?:yes|да)\b", re.I)
_OTHER = re.compile(r"^other\b", re.I)
EU_UK = {"AT", "BE", "BG", "HR", "CY", "CZ", "DK", "EE", "FI", "FR", "DE", "GR", "HU", "IE", "IT", "LV", "LT",
         "LU", "MT", "NL", "PL", "PT", "RO", "SK", "SI", "ES", "SE", "GB", "UK"}


def _opt(options: list[str], rx: re.Pattern) -> str | None:
    return next((o for o in options if rx.search(o.strip())), None)


def _country(kb) -> str | None:
    loc = kb.profile.location or ""
    return loc.rsplit(",", 1)[-1].strip() or None


def _current_employer(kb) -> str | None:
    jobs = [r for r in kb.roles if r.kind == "job"]
    if not jobs:
        return None
    now = [r for r in jobs if not r.end]
    return (now or sorted(jobs, key=lambda r: r.end or "")[-1:])[0].employer


def _current_title(kb) -> str | None:
    jobs = [r for r in kb.roles if r.kind == "job"]
    if not jobs:
        return None
    now = [r for r in jobs if not r.end]
    return (now or sorted(jobs, key=lambda r: r.end or "")[-1:])[0].title or None


def _bucket(options: list[str], years: int) -> str | None:
    """'5-7 years' style options: the one whose range holds `years`."""
    for o in options:
        nums = [int(n) for n in re.findall(r"\d+", o)]
        if not nums:
            continue
        lo, hi = (nums[0], nums[1]) if len(nums) > 1 else (nums[0], 10 ** 6)
        if re.search(r"less|under|fewer|<", o, re.I):
            lo, hi = 0, nums[0] - 1 if len(nums) == 1 else nums[-1]
        if lo <= years <= hi:
            return o
    return None


def derive(label: str, kind: str, options: list[str], kb, policy, company: str = "",
           source: str = "") -> str | None:
    """The answer by rule, or None. Never a claim the KB does not hold."""
    text = " ".join(label.split())
    if options and (any(_MARKETING.search(o) for o in options) or re.search(r"opt[- ]?in .*(?:whatsapp|sms|text)",
                                                                              text, re.I)):
        return _opt(options, re.compile(r"^no\b", re.I))      # SMS / WhatsApp / marketing: the private choice
    if _DEMOGRAPHIC.search(text) and options:
        return _opt(options, _DECLINE)
    if _DEMOGRAPHIC.search(text) and kind in ("text", "textarea"):
        # A free-text "Pronouns" field (Ashby, seen 2026-12-05): the same private choice as the options.
        return "Prefer not to say"
    m = _WORKED_AT.search(text)
    if m and options:
        named = (m.group(1) or m.group(2) or "").strip().lower()
        employers = [e.lower() for e in kb.employers()]
        if any(e and (e in named or e in text.lower()) for e in employers):
            return None                         # a former employer: the owner answers
        if company and company.lower() not in text.lower() and company.lower() not in named:
            return None                         # names someone else: not sure who
        return _opt(options, _NEGATIVE)
    if _CONSENT.search(text):
        if not options or kind == "checkbox":
            return "Yes"
        return _opt(options, re.compile(r"^(?:yes|i agree|i acknowledge|i confirm|agree|acknowledge)", re.I))
    if _SANCTIONS.search(text) and re.search(r"resid|live|citizen", text, re.I) and options:
        home = (kb.profile.location or "").lower()
        return _opt(options, _YES if _SANCTIONS.search(home) else _NEGATIVE)
    if _EU_RIGHT.search(text) and options:
        auth = {c.upper() for c in policy.work_authorized_countries}
        return _opt(options, _YES) if auth & EU_UK else _opt(options, re.compile(r"^no\b", re.I))
    if _COUNTRY.search(text):
        country = _country(kb)
        if not country:
            return None
        if not options:
            return kb.profile.location if re.search(r"location|city", text, re.I) else country
        hit = next((o for o in options if o.strip().lower() == country.lower()), None)
        return hit or _opt(options, _OTHER)
    if _EMPLOYER.search(text) and not options:
        return _current_employer(kb)
    if _TITLE.search(text) and not options:
        return _current_title(kb)
    if _US_ONLY.search(text) and not options and (_country(kb) or "").strip().lower() not in (
            "us", "usa", "united states", "united states of america"):
        return "Not applicable: I am not located in the US"
    if _YEARS.search(text) and options:
        from .forms import _years, general_experience
        if not general_experience(text):
            return None

        y = _years(kb)
        return _bucket(options, int(y)) if y else None
    if _HEARD.search(text) and options:
        if source == "linkedin_email":
            hit = _opt(options, re.compile(r"linkedin", re.I))
            if hit:
                return hit
        hit = _opt(options, re.compile(r"company (?:website|site|career)|careers? (?:page|site|website)|"
                                       r"job board|website", re.I))
        return hit or _opt(options, _OTHER)
    if policy.absent_experience == "no" and _EXPERIENCE.search(text) and options:
        return _opt(options, _NEGATIVE)
    return None


def names_own_employer(label: str, kb) -> bool:
    """"Have you worked at <one of the owner's employers>?": a saved generic "No" must not answer it."""
    text = " ".join(label.split()).lower()
    return bool(_WORKED_AT.search(text)) and any(e and e.lower() in text for e in kb.employers())
