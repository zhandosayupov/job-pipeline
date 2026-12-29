"""Answers for application form fields, resolved on the VM where the KB and the policy live (S4).

The worker scans a form and sends its fields here; this module decides every value or marks the field
unanswered. Nothing is generated: values come from the profile, the CV/letter artifacts, verbatim
answers.yaml entries, or the policy's work-authorization rule (ADR 0016). Unknown means unanswered,
which turns the application into an approval card.
"""
from __future__ import annotations

import hashlib
import json
import re
from dataclasses import dataclass, field
from typing import Literal

from pydantic import BaseModel, Field

from ..config.settings import PolicyCfg
from .kb import KnowledgeBase
from .policy import needs_sponsorship


class FormField(BaseModel):
    key: str                                   # selector or name the worker can fill again
    label: str
    kind: Literal["text", "textarea", "email", "tel", "url", "select", "radio", "checkbox", "checkboxes", "file",
                  "combobox", "buttons", "date", "number"] = "text"
    required: bool = False
    options: list[str] = Field(default_factory=list)


class FieldAnswer(BaseModel):
    key: str
    value: str
    source: Literal["profile", "kb_answer", "policy", "cv", "letter", "posting"]
    topic: str | None = None


@dataclass
class Resolution:
    answers: list[FieldAnswer] = field(default_factory=list)
    unanswered: list[FormField] = field(default_factory=list)
    topics_asked: set[str] = field(default_factory=set)
    topics_preapproved: set[str] = field(default_factory=set)
    fields: list[FormField] = field(default_factory=list)

    def manifest(self) -> list[dict]:
        return sorted(({"key": a.key, "value": a.value} for a in self.answers), key=lambda d: d["key"])

    def manifest_hash(self) -> str:
        """What the submit compares with the approved fill: every REQUIRED question, by its label (field ids
        are regenerated on each load by React forms) and its value; a new required question changes it.
        Optional fields are left out: one answered between fill and submit sent 46 submits back for nothing
        (2026-12-04). Without the field list (old callers), every key counts as before."""
        if not self.fields:
            return manifest_hash(self.manifest() + [{"key": f.key, "value": None} for f in self.unanswered])
        values = {a.key: a.value for a in self.answers}
        required = [{"key": " ".join(f.label.lower().split()), "value": values.get(f.key)}
                    for f in self.fields if f.required and f.kind != "file"]
        return manifest_hash(required)


def manifest_hash(manifest: list[dict]) -> str:
    blob = json.dumps(sorted(manifest, key=lambda d: d["key"]), ensure_ascii=False, sort_keys=True)
    return hashlib.sha256(blob.encode("utf-8")).hexdigest()


TOPICS: list[tuple[str, re.Pattern]] = [
    ("compensation", re.compile(r"salary|compensation|expected (?:pay|total|base)|pay expectation|desired pay|"
                                r"зарплат|заработн|оклад|ожидани\w+ по (?:доходу|зарплате)", re.I)),
    ("visa", re.compile(r"visa|sponsor|work permit|authori[sz]ed to work|eligib\w+ to work|right to work|"
                        r"legally (?:able|permitted) to work|виз\w*|разрешени\w+ на работу", re.I)),
    ("citizenship", re.compile(r"citizenship|nationality|passport|гражданств", re.I)),
    ("notice_period", re.compile(r"notice period|when can you start|start date|earliest start|availability|"
                                 r"когда (?:сможете|готовы) (?:выйти|приступить)", re.I)),
    ("start_date", re.compile(r"\bstart\b.*\bdate\b", re.I)),
    ("reason_for_leaving", re.compile(r"reason for leaving|why (?:are you|do you want to) leav|причин\w+ ухода", re.I)),
    ("references", re.compile(r"\breferences?\b|referee|рекомендаци", re.I)),
    ("relocation", re.compile(r"relocat|переезд", re.I)),
]
_PROFILE: list[tuple[str, re.Pattern]] = [
    ("languages", re.compile(r"language skill|languages? (?:do )?you speak|spoken languages|languages? spoken|"
                             r"which languages|языки", re.I)),
    ("years_experience", re.compile(r"years of (?:[\w-]+ ){0,4}experience|how many years|опыт\w* работы.*лет|"
                                    r"сколько лет", re.I)),
    ("work_location", re.compile(r"address from which you plan|where do you plan (?:on|to) work|"
                                 r"plan(?:ning)? to work from|"
                                 r"where (?:are|will) you (?:be )?(?:based|located|working from)|payroll", re.I)),
    ("projects_link", re.compile(r"open[- ]source|side projects?|(?:ai|personal) projects?|link (?:to )?(?:your )?"
                                 r"(?:projects|work|code)", re.I)),
    # before first/last: "First and Last Name" is the full name, not the surname (Sentry, seen 2026-12-05)
    ("full_name", re.compile(r"first (?:and|&) last name|first name (?:and|&) (?:last name|surname)|"
                             r"имя и фамилия|vor-? und (?:nach|zu)name|vollständiger name|volledige naam|^naam$|"
                             r"nom complet|nombre completo", re.I)),
    ("first_name", re.compile(r"first name|given name|^name \(first\)|^имя$|^vorname|^voornaam|^pr[ée]nom", re.I)),
    ("last_name", re.compile(r"last name|surname|family name|^фамилия|^(?:nach|familien)name|^achternaam|"
                             r"^nom de famille|^apellidos?\b", re.I)),
    ("full_name", re.compile(r"^(?:full |legal |preferred (?:full )?)?name\b|^фио|^имя и фамилия", re.I)),
    ("country", re.compile(r"^country(?: of residence)?$|^country you (?:live|reside) in|^страна", re.I)),
    ("email", re.compile(r"e-?mail|почта", re.I)),
    ("phone", re.compile(r"phone|mobile|телефон|tel[ée]?fo+n|t[ée]l[ée]phone|handynummer", re.I)),
    ("linkedin", re.compile(r"linkedin", re.I)),
    ("github", re.compile(r"github", re.I)),
    ("website", re.compile(r"website|portfolio|personal (?:site|url)|сайт", re.I)),
    ("location", re.compile(r"^(?:current )?(?:location|city)|where are you (?:based|located)|город", re.I)),
]
_RESUME = re.compile(r"resume|cv\b|curriculum|lebenslauf|резюме", re.I)
_LETTER = re.compile(r"cover letter|motivation|why .*(?:join|interested|company)|^why [\w .&'-]{1,40}\?$|"
                     r"why do you want|why are you interested|what attracted you|what (?:excites|interests) you|"
                     r"what draws you|anschreiben|motivationsschreiben|сопроводительн|"
                     r"почему (?:вы )?(?:хотите|мы)", re.I)
_YES = re.compile(r"^(yes|да)\b", re.I)
_NO = re.compile(r"^(no|нет)\b", re.I)


def topic_of(label: str) -> str | None:
    for topic, rx in TOPICS:
        if rx.search(label):
            return topic
    return None


def _profile_value(kind: str, kb: KnowledgeBase) -> str | None:
    p = kb.profile
    first, _, last = p.name.partition(" ")
    return {
        "first_name": first, "last_name": last or None, "full_name": p.name, "email": p.email, "phone": p.phone,
        "linkedin": p.links.get("linkedin"), "github": p.links.get("github"),
        "website": p.links.get("site") or p.links.get("website"), "location": p.location,
        "country": (p.location or "").rsplit(",", 1)[-1].strip() or None,
        "years_experience": _years(kb),
        "languages": "; ".join(p.languages) or None,
        "work_location": p.location,
        "projects_link": _projects_link(kb),
    }.get(kind)


def _years(kb: KnowledgeBase) -> str | None:
    """Whole years of work, from the roles' own dates (the truth gate counts them the same way)."""
    from .truth import _experience_years

    years = _experience_years(kb)
    return str(int(years)) if years >= 1 else None


# Words a question about all the owner's years may use. Any other word names a technology or a field ("with AWS",
# "Java experience"), and the total is no answer to it: Keyrock was told 3 years of Rust, Tokio, AWS and HFT
# (2026-12-05).
_GENERAL_EXPERIENCE_WORDS = frozenset(
    "how many years year yrs of experience do you have had got possess bring total overall professional relevant "  # noqa: SIM905
    "work working commercial industry full time paid software engineering development programming coding tech "
    "technology it role position similar field engineer developer the a an as in within number please specify enter "
    "state indicate what is your career required optional numeric answer "
    "сколько лет опыт опыта опытом работы работали у вас вашего ваш общий всего коммерческий коммерческого "
    "разработки разработке программирования профессиональный профессионального в ит".split())


def general_experience(label: str) -> bool:
    """«How many years of experience do you have?», not of something in particular."""
    return all(w.isdigit() or w in _GENERAL_EXPERIENCE_WORDS for w in re.findall(r"[\w+#]+", label.lower()))


def _projects_link(kb: KnowledgeBase) -> str | None:
    gh = kb.profile.links.get("github")
    projects = [f"{r.employer}: {r.link}" for r in kb.roles if r.kind == "project" and r.link]
    return "; ".join([x for x in [gh, *projects] if x]) or None


def _pick_many(options: list[str], wanted: str) -> str | None:
    """Several answers ("English (B2); Russian (native)") onto checkbox options: each part by its
    first word ("English" -> "English (ENG)"); parts with no option go to "Other" when there is one."""
    picked: list[str] = []
    other = next((o for o in options if o.strip().lower() == "other"), None)
    for part in [x.strip() for x in wanted.split(";") if x.strip()]:
        head = part.split()[0].strip("(),").lower()
        hit = next((o for o in options if o.strip() and o.strip().lower().split()[0].strip("(),") == head), None)
        hit = hit or _pick_option(options, part)
        hit = hit if hit in options else other
        if hit and hit not in picked:
            picked.append(hit)
    return "; ".join(picked) or None


def _pick_option(options: list[str], wanted: str) -> str | None:
    """Map an answer onto a select/radio option: exact, yes/no, then one inside the other."""
    if not options:
        return wanted
    low = wanted.strip().lower()
    for o in options:
        if o.strip().lower() == low:
            return o
    if _YES.match(low) or _NO.match(low):
        rx = _YES if _YES.match(low) else _NO
        for o in options:
            if rx.match(o.strip()):
                return o
    for o in options:
        # whole words: "No" is not in "Not sure", nor "Male" in "female engineer", nor "Java" in "JavaScript"
        opt = o.strip().lower()
        if low and opt and (_has_words(opt, low) or (len(opt) > 1 and _has_words(low, opt))):
            return o
    return None


def _has_words(text: str, words: str) -> bool:
    return re.search(rf"(?<!\w){re.escape(words)}(?!\w)", text) is not None


_COUNTRIES = {
    "US": re.compile(r"\b(?:U\.?S\.?A?|United States|America)\b"), "CA": re.compile(r"\bCanada\b"),
    "GB": re.compile(r"\b(?:UK|U\.K\.|United Kingdom|Britain)\b"), "DE": re.compile(r"\bGermany\b"),
    "NL": re.compile(r"\bNetherlands\b"), "IE": re.compile(r"\bIreland\b"),
    "SG": re.compile(r"\bSingapore\b"), "AE": re.compile(r"\b(?:UAE|Dubai|United Arab Emirates)\b"),
    "KZ": re.compile(r"\bKazakhstan\b"),
}
_ONSITE = re.compile(r"on-?site|in[- ]person|in-office|in (?:the|our)(?: [\w.-]+){0,3} office|"
                     r"\boffice\b.{0,40}\b(?:days?|week)\b|\b(?:days?|week)\b.{0,40}\boffice\b", re.I)
_YN_START = re.compile(r"^(?:are|do|did|have|will|would|is|can)\b", re.I)
_YEARS_ASKED = re.compile(r"\d+\s*\+?\s*(?:years?|yrs?|лет|года?)\b", re.I)   # «5+ years of Python» is not a yes/no
_US_PERSON = re.compile(r"\bU\.?S\.? (?:person|citizen|national)|green card|permanent resident", re.I)
_BASED_IN = re.compile(r"(?:currently )?(?:based|located|living|residing|reside|live) in (?:the )?"
                       r"([A-Z][\w .,'-]{1,40}?)\s*\??$", re.I)
_EXPERIENCE_YN = re.compile(r"^(?:have you|do you have|are you)\b.*\b"
                            r"(?:experience|expereince|worked|used|familiar|built)", re.I)


def _derived_yes(label: str, kb: KnowledgeBase, options: list[str]) -> str | None:
    """Yes/no questions the knowledge base settles without a new claim: on-site work (the owner's own
    remote answer says on-site is fine) and experience with a technology the KB proves (a fact's tech
    or a skill). The absence of a technology is never turned into "No": that stays the owner's."""
    if options and not any(_YES.match(o.strip()) for o in options):
        return None
    if _US_PERSON.search(label) and kb.profile.citizenship:
        us = kb.profile.citizenship.strip().lower() in ("us", "usa", "united states", "american")
        return "Yes" if us else "No"
    m = _BASED_IN.search(label)
    if m and _YN_START.search(label) and kb.profile.location:
        place = m.group(1).strip(" ,.").lower()
        here = kb.profile.location.lower()
        return "Yes" if place and (place in here or any(w in place for w in here.replace(",", " ").split())) else "No"
    if _ONSITE.search(label):
        a = kb.answer_for("remote work")
        return "Yes" if a and re.search(r"on-?site", a.answer, re.I) else None
    if _EXPERIENCE_YN.search(label) and not _YEARS_ASKED.search(label):
        tech = {t.lower() for f in kb.facts for t in f.tech} | {
            x.lower() for items in kb.profile.skills.values() for x in items}
        tokens = [w.rstrip(".,?-/") for w in re.findall(r"[A-Za-z][A-Za-z0-9+#./-]*", label)]
        known = [w for w in tokens if len(w) > 1 and w.lower() in tech]
        # A name the KB lacks next to one it has ("Python and AWS", "C++ and Tokio") would be claimed by «Yes».
        foreign = [w for w in tokens[1:] if w.lower() not in tech and w not in ("I",)
                   and (w[:1].isupper() or any(c in w for c in "+#"))]
        if known and not foreign:
            return "Yes"
    return None


def _work_auth_answer(label: str, policy: PolicyCfg, job_country: str | None, kb: KnowledgeBase) -> str | None:
    """Visa questions answered by rule; None when the job's country is unknown (never guess)."""
    if re.search(r"citizenship|nationality|passport|гражданств", label, re.I) and not _YN_START.search(label):
        return kb.profile.citizenship
    need = needs_sponsorship(policy, job_country)
    if need is None:
        # The question may name the country itself: "...right to work in the US or Canada?"
        named = [c for c, rx in _COUNTRIES.items() if rx.search(label)]
        if named:
            need = any(c not in policy.work_authorized_countries for c in named)
    if need is None:
        return None
    if re.search(r"(?:require|need|will you need|now or in the future).*sponsor|sponsorship.*(?:require|need)|"
                 r"нужн\w+ .*виз|потребуется .*виз", label, re.I):
        return "Yes" if need else "No"
    if re.search(r"authori[sz]ed|eligib|right to work|legally|permitted|разрешени", label, re.I):
        return "No" if need else "Yes"
    return None


# Greenhouse's employment block: #company-name-0, #title-0, #start-date-month-0, #start-date-year-0,
# #end-date-month-0, #end-date-year-0 (also start-month--0 / start-year--0). Index 0 is the most recent job.
# These came out of the general rules as nonsense ("The provided facts do not mention...", the notice
# period in the year box, 2026-12-07): they are filled from the KB's roles, or left empty.
_EMPLOYMENT_KEY = re.compile(r"(company-name|title|start-date-month|start-date-year|end-date-month|end-date-year|"
                             r"start-month|start-year|end-month|end-year)-+(\d+)$")
_MONTHS = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October",
           "November", "December"]


def employment_value(key: str, options: list[str], kb: KnowledgeBase) -> str | None:
    """The value for one field of the employment block, from the KB's roles (jobs only, newest first)."""
    m = _EMPLOYMENT_KEY.search(key.lstrip("#"))
    if not m:
        return None
    jobs = sorted((r for r in kb.roles if r.kind == "job"), key=lambda r: r.start, reverse=True)
    idx = int(m.group(2))
    if idx >= len(jobs):
        return None
    role, part = jobs[idx], m.group(1)
    if part == "company-name":
        return role.employer
    if part == "title":
        return role.title or None
    date = role.start if part.startswith("start") else role.end
    if not date:
        return None                                   # a current job: no end date
    year, _, month = date.partition("-")
    if part.endswith("year"):
        return year
    if not month:
        return None
    name = _MONTHS[int(month) - 1]
    if not options:
        return name
    return _pick_option(options, name) or _pick_option(options, str(int(month))) or _pick_option(options, month)


def resolve(fields: list[FormField], kb: KnowledgeBase, policy: PolicyCfg, *, job_country: str | None,
            lang: str = "en", cv_path: str | None = None, letter: str | None = None,
            posting_salary: str | None = None) -> Resolution:
    res = Resolution(fields=list(fields))
    for f in fields:
        label = " ".join(f.label.split())
        value, source, topic, mode = None, None, None, None

        if _EMPLOYMENT_KEY.search(f.key.lstrip("#")):
            value = employment_value(f.key, f.options, kb)
            if value is not None:
                res.answers.append(FieldAnswer(key=f.key, value=value, source="profile", topic=None))
            elif f.required:
                res.unanswered.append(f)
            continue
        if f.kind == "file":
            if _RESUME.search(label) and cv_path:
                value, source = cv_path, "cv"
            elif _LETTER.search(label) and letter:
                value, source = letter, "letter"   # worker uploads it as a text file
        elif _LETTER.search(label) and f.kind == "textarea" and letter:
            value, source = letter, "letter"
        else:
            topic = topic_of(label)
            if topic:
                res.topics_asked.add(topic)
                mode = policy.sensitive_answers.get(topic, policy.sensitive_answers.get("default", "preapproved"))
                if topic not in policy.sensitive_topics:
                    mode = "preapproved"
                if mode == "work_authorization":
                    value, source = _work_auth_answer(label, policy, job_country, kb), "policy"
                    if value is None:            # the rule cannot tell: the owner's own answer, if saved
                        a = kb.answer_for(label)
                        if a:
                            value = a.answer_ru if lang == "ru" and a.answer_ru else a.answer
                            source = "kb_answer"
                elif mode == "posting_range" and posting_salary:
                    value, source = posting_salary, "posting"
                elif mode == "salary_rule" and _PAID_NOW.search(label):
                    a = kb.answer_for(label)     # what the owner earns now is a fact: never the rule's number
                    if a:
                        value, source = (a.answer_ru if lang == "ru" and a.answer_ru else a.answer), "kb_answer"
                elif mode == "salary_rule":
                    value = salary_answer(policy, job_country, posting_salary)
                    source = "posting" if posting_salary else "policy"
                elif mode == "preapproved":
                    a = kb.answer_for(label)
                    if a:
                        value = a.answer_ru if lang == "ru" and a.answer_ru else a.answer
                        source = "kb_answer"
                if value is not None:
                    res.topics_preapproved.add(topic)
            else:
                for kind, rx in _PROFILE:
                    if rx.search(label):
                        if kind != "years_experience" or general_experience(label):
                            value, source = _profile_value(kind, kb), "profile"
                        break
                from .derive import names_own_employer

                if value is None and not names_own_employer(label, kb):
                    a = kb.answer_for(label)
                    if a:
                        value = a.answer_ru if lang == "ru" and a.answer_ru else a.answer
                        source = "kb_answer"
                if value is None and f.kind in ("buttons", "radio", "select", "combobox", "checkbox", "text"):
                    derived = _derived_yes(label, kb, f.options)
                    if derived:
                        value, source = derived, "kb_answer"
                if value is None and f.kind == "checkboxes" and re.search(r"programming|language|coding|tech",
                                                                         label, re.I):
                    langs = kb.profile.skills.get("languages") or []
                    if langs and any(o.lower() in ("c++", "python", "rust", "java", "go") for o in f.options):
                        value, source = "; ".join(langs), "profile"

        if (value is not None and topic == "notice_period" and f.kind in ("text", "number")
                and re.search(r"\b(?:months?|weeks?|days?)\b", label, re.I)
                and re.search(r"immediately|no notice period|right away|asap", value, re.I)):
            value = "0"      # "Notice Period (months)" with "Immediately..." saved (Ashby, 7 failed 2026-12-05)
        if value is not None and f.kind == "number":
            value = _as_number(value, label, topic, job_country, published=source == "posting")
        if value is not None and f.kind == "date":
            value = start_date_from(value)          # "Two weeks after..." -> a date; else asked
        elif value is not None and f.kind == "checkboxes":
            value = _pick_many(f.options, value)
        elif value is not None and f.kind in ("select", "radio", "checkbox", "combobox", "buttons"):
            picked = _pick_option(f.options, value)
            if picked is None and ((source == "profile" and not topic)
                                   or (source == "policy" and mode == "work_authorization")):
                # A profile rule that does not fit the options ("8+ years ...?" -> "12" vs Yes/No, seen live
                # 2026-12-05): the owner's own saved answer to this question, if any. Likewise a visa rule's
                # Yes/No against a form's own list of right-to-work statuses (Monzo, Octopus, SpaceX,
                # 2026-12-11: the saved answer was never tried and the form was filled again every 15 min).
                a = kb.answer_for(label)
                if a:
                    picked = _pick_option(f.options, a.answer_ru if lang == "ru" and a.answer_ru else a.answer)
                    source = "kb_answer"
            value = picked
            if value is not None and f.kind == "combobox" and not f.options and len(value) > 40:
                value = None        # a sentence typed into a list with unknown options: ask instead
        if value is None or source is None:
            if f.required or topic:
                res.unanswered.append(f)
            continue
        res.answers.append(FieldAnswer(key=f.key, value=value, source=source, topic=topic))
    return res


_PAID_NOW = re.compile(r"\b(?:current|present|previous|last|most recent)\b[^.?!]{0,30}\b(?:salary|compensation|pay)\b|"
                       r"\b(?:salary|compensation|pay)\b[^.?!]{0,30}\b(?:now|at present|at the moment|"
                       r"currently(?!\s+(?:look|seek|expect|target|aim|want|hop|desir)))\b|"
                       r"(?:текущ|нынешн|предыдущ|последн)\w+[^.?!]{0,30}(?:зарплат|заработн|оклад|доход)", re.I)
_OTHER_CURRENCY = re.compile(r"\b(?:eur|euros?|gbp|chf|pln|sek|nok|dkk|czk|huf|ron|kzt|rub|inr|cad|aud|sgd|aed)\b|"
                             r"[€£₸₽₹]|zł|local currency", re.I)
_MONTHLY = re.compile(r"monthly|per month|a month|/\s*month|monatlich|monatsgehalt|mensuel|в месяц|месячн", re.I)
_SHORT_PERIOD = re.compile(r"hourly|per hour|daily|day rate|weekly|per week|почасов", re.I)
_AMOUNT = re.compile(r"\d+(?:[ ,]\d{3})*(?:\.\d+)?(?:\s*[kк](?![a-zа-я]))?", re.I)


def _as_number(value: str, label: str, topic: str | None, job_country: str | None,
               published: bool = False) -> str | None:
    """A number field takes digits only: «200,000 USD per year» typed into one left it empty (13 applications,
    2026-12-13). None when the bare number would not say the same as the answer: a range, another currency than
    the answer's (or an unnamed one outside the US), an hourly or daily rate. `published`: the amount is the posting's
    own, so a field that names no currency means the posting's."""
    found = _AMOUNT.findall(value)
    if len(found) != 1:
        return None
    text = found[0].rstrip("kKкК ").replace(",", "").replace(" ", "")
    number = float(text) * (1000 if found[0].rstrip()[-1] in "kKкК" else 1)
    if topic == "compensation" and value.strip() != found[0].strip():       # a bare number is the owner's own
        if _SHORT_PERIOD.search(label) or (re.search(r"local currency", label, re.I) and not published):
            return None
        asked, given = _currencies(label), _currencies(value)
        if given and asked and asked != given and not (asked == {"$"} and given == {"USD"}):
            return None
        if not given and _OTHER_CURRENCY.search(label):
            return None
        if not published and (re.search(r"usd|\$", value, re.I) and not re.search(r"usd|\$", label, re.I)
                and (job_country or "").upper() != "US"):
            return None
        if _MONTHLY.search(label) and re.search(r"year|annual|annum|год", value, re.I):
            number /= 12
        elif _MONTHLY.search(value) and _YEARLY.search(label):
            return None                                  # a 13th salary, bonuses: not for us to multiply
    if number.is_integer() or topic == "compensation":
        return str(round(number))
    return str(number)


_SALARY = re.compile(r"(\d{1,3}(?:[,. \u00a0\u2009\u202f]\d{3})+(?!\d)|\d+)([.,]\d{1,2}(?=\s?[kк](?!\w))|\.\d+)?"
                     r"(\s?[kк](?!\w))?", re.I)
_MILLIONS = re.compile(r"\d\s?(?:m|mio|mln|mn|млн|м)(?!\w)|\bmillions?\b|миллион", re.I)


def _salary_top(posting_salary: str | None) -> int | None:
    """The upper bound of a published salary ("$120,000 - $175,000", "$120k - $175k", "до 1 500 000 ₸"): its largest
    number; "€51.000" is fifty-one thousand, as Germans write it. Millions are not read: "$2M" beside a salary is
    somebody's funding, and a wrong number would be sent."""
    text = re.sub(r"\b401\s?\(?k\)?", " ", posting_salary or "", flags=re.I)        # the pension plan
    nums = [int(float(re.sub(r"\D", "", whole) + part.replace(",", ".")) * (1000 if k else 1))
            for whole, part, k in _SALARY.findall(text)]
    return max(nums) if nums else None


_CURRENCIES = [(code, re.compile(rx, re.I)) for code, rx in (
    ("CAD", r"\bcad\b|\bca?\$"), ("AUD", r"\baud\b|\bau?\$"), ("SGD", r"\bsgd\b|\bs\$"), ("HKD", r"\bhkd\b|\bhk\$"),
    ("USD", r"\busd\b|\bus\$"), ("EUR", r"\beur(?:os?)?\b|€"), ("GBP", r"\bgbp\b|£"), ("CHF", r"\bchf\b"),
    ("PLN", r"\bpln\b|zł"), ("SEK", r"\bsek\b"), ("NOK", r"\bnok\b"), ("DKK", r"\bdkk\b"), ("CZK", r"\bczk\b"),
    ("HUF", r"\bhuf\b"), ("RON", r"\bron\b"), ("INR", r"\binr\b|₹"), ("AED", r"\baed\b"), ("KZT", r"\bkzt\b|₸"),
    ("RUB", r"\brub\b|₽|руб"), ("JPY", r"\bjpy\b"), ("CNY", r"\bcny\b|\brmb\b|\bcn¥"))]
_BIG_UNIT = {"EUR", "GBP", "USD", "CAD", "AUD", "SGD", "CHF", "$"}      # one unit is about a dollar
_YEARLY = re.compile(r"year|annual|annum|\bp\.?a\b|yearly|\bгод|jahr", re.I)


def _currencies(text: str) -> set[str]:
    """The currencies a text names. A bare «$» stays «$»: in Canada or Singapore it is another dollar;
    a bare «¥» stays «¥»."""
    found = {code for code, rx in _CURRENCIES if rx.search(text)}
    bare = re.search(r"(?<![a-z])\$", text, re.I) and not found & {"USD", "CAD", "AUD", "SGD", "HKD"}
    if bare:
        found.add("$")
    if re.search("[¥￥]", text) and not found & {"JPY", "CNY"}:
        found.add("¥")                                   # yen or yuan: the country tells
    return found


def posting_answer(posting_salary: str, job_country: str | None) -> str | None:
    """The upper bound of the posting's own range, in its currency and for its period ("€80,000 - 95,000" ->
    "95,000 EUR per year"). None (the owner is asked) when the text does not say one clear yearly or monthly amount."""
    top, money = _salary_top(posting_salary), _currencies(posting_salary)
    if not top or len(money) != 1 or _SHORT_PERIOD.search(posting_salary) or _MILLIONS.search(posting_salary):
        return None
    code = money.pop()
    if code == "¥":
        code = {"JP": "JPY", "CN": "CNY"}.get((job_country or "").upper(), "")
        if not code:
            return None
    if code == "$" and (job_country or "").upper() == "US":
        code = "USD"
    if _MONTHLY.search(posting_salary):
        period = "month"
    elif _YEARLY.search(posting_salary) or (code in _BIG_UNIT and top >= 30_000):
        period = "year"                                  # nobody pays 30,000 a month without saying so
    else:
        return None                                      # "€10k", "2000 EUR": a bonus, a month, a year?
    if code in _BIG_UNIT and (top >= 1_000_000 or (period == "year" and top < 1_000)):
        # somebody's funding, two numbers read as one, or "60-95" that meant thousands
        return None
    amount = f"${top:,}" if code == "$" else f"{top:,} {code}"
    return f"{amount} per {period}"


def salary_answer(policy: PolicyCfg, job_country: str | None, posting_salary: str | None) -> str | None:
    """salary_rule: the posting's own range when it has one (the owner, 2026-12-23): its upper bound, or the range as
    written in a market country; None (asked) when it cannot be read. Without a range: asked in a market country,
    elsewhere the owner's amount for that country (salary_by_country) or the floor in USD a year."""
    top = _salary_top(posting_salary)
    if (job_country or "").upper() in {c.upper() for c in policy.salary_market_countries}:
        return posting_salary.strip() if top and posting_salary else None
    if posting_salary and posting_salary.strip():
        return posting_answer(posting_salary, job_country)
    own = {c.upper(): text.strip() for c, text in policy.salary_by_country.items()}
    return own.get((job_country or "").upper()) or f"{policy.salary_floor_usd_year:,} USD per year"


_WORDS = {"one": 1, "two": 2, "three": 3, "four": 4, "six": 6, "eight": 8, "a": 1, "an": 1,
          "одну": 1, "один": 1, "две": 2, "два": 2, "три": 3, "четыре": 4}


_FULL_DATE = re.compile(r"\b(20[0-9]{2})-([0-9]{1,2})-([0-9]{1,2})\b|\b([0-9]{1,2})\.([0-9]{1,2})\.(20[0-9]{2})\b|"
                        r"\b([0-9]{1,2})/([0-9]{1,2})/(20[0-9]{2})\b")


def start_date_from(answer: str, today=None) -> str | None:
    """A date picker asks when the owner can start: the date their own saved notice answer gives
    ("Two weeks after signing the offer" -> today + 14 days), as MM/DD/YYYY. A date written out (2027-01-25,
    25.01.2027, 01/25/2027) is used as it is unless it has passed. None when it names no date and no span."""
    from datetime import date, timedelta

    m = _FULL_DATE.search(answer or "")
    if m:
        y, mo, d = (int(x) for x in (m.group(1, 2, 3) if m.group(1) else m.group(6, 5, 4) if m.group(4)
                                     else m.group(9, 7, 8)))
        try:
            day = date(y, mo, d)
        except ValueError:
            return None
        return day.strftime("%m/%d/%Y") if day >= (today or date.today()) else None
    if re.search(r"\btomorrow\b|\bзавтра\b", answer or "", re.I):
        return ((today or date.today()) + timedelta(days=1)).strftime("%m/%d/%Y")
    if re.search(r"\b(?:immediately|right away|asap|as soon as possible|no notice period)\b|"
                 r"сразу|немедленно|в любое время", answer or "", re.I):
        # "Immediately" (seen live 2026-12-05: the date picker stayed unanswered): the next Monday
        # rather than today, so the date is still in the future when the form is read.
        d = today or date.today()
        return (d + timedelta(days=7 - d.weekday())).strftime("%m/%d/%Y")
    m = re.search(r"(\d+|[a-zа-я]+)\s+(day|week|month|дн|недел|месяц)", answer or "", re.I)
    if not m:
        return None
    n = int(m.group(1)) if m.group(1).isdigit() else _WORDS.get(m.group(1).lower())
    if not n:
        return None
    unit = m.group(2).lower()
    days = n * (1 if unit.startswith(("day", "дн")) else 7 if unit.startswith(("week", "недел")) else 30)
    return ((today or date.today()) + timedelta(days=days)).strftime("%m/%d/%Y")
