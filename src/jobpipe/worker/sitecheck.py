"""What a page says about the application, read the way a person reads it (ADR 0032).

Pure functions over the URL, the HTTP status and the page's visible text, so every rule has a unit test:
  * gone     the posting no longer exists (400/404/410, "this job is closed", a dead domain): skipped quietly
  * login    the site wants the owner signed in: the owner is called, nothing is typed for them
  * cookies  which banner button to press: reject / necessary only first, a "save my choices" after
             opening the settings (optional cookies are off there by default) next
"""
from __future__ import annotations

import re
from urllib.parse import urlsplit


class ApplyError(Exception):
    pass


class GoneError(ApplyError):
    """The posting is closed, expired or its site is gone: normal, not an incident."""


class LoginRequired(ApplyError):
    """The site wants the owner signed in before applying."""


class BlockedError(ApplyError):
    """The service refuses us (403/429, rate limit, spam filter): stop this site and tell the owner."""


BLOCKED_STATUS = {403, 429}
BLOCKED_TEXT = re.compile(
    r"too many (?:requests|applications|attempts)|rate limit|access (?:is )?denied|"
    r"(?:flagged|marked) as spam|suspicious activity|you have been blocked|request (?:was )?blocked|"
    r"слишком много (?:запросов|откликов|попыток)|доступ (?:запрещ|ограничен)|превышен лимит", re.I)
# A company refusing a candidate over its own limit (Ramp: "You have reached your application limit",
# 2 in 60 days; OpenAI: "may not apply more than 5 times in any 180 day span"; seen 2026-12-06).
LIMIT_TEXT = re.compile(r"reached (?:your|the) application limit|may not apply more than \d+ times|"
                        r"limit applications to|application limit (?:has been )?reached", re.I)
CAPTCHA_TEXT = re.compile(r"complete the (?:verification|captcha|security) challenge|"
                          r"verify (?:that )?you are (?:a )?human|подтвердите, что вы не робот", re.I)


def blocked(status: int | None, text: str) -> str | None:
    if status in BLOCKED_STATUS:
        return f"HTTP {status}"
    m = BLOCKED_TEXT.search(text[:20000])
    return f"«{m.group(0)[:80]}»" if m else None


def left_the_job(opened: str | None, now: str) -> bool:
    """An ATS that sends a closed job to the company's board (Greenhouse, seen live 2026-12-05): the page
    opened at /jobs/<id> and now shows the board itself, on the same host."""
    if not opened or not now:
        return False
    a, b = urlsplit(opened), urlsplit(now)
    m = re.search(r"/jobs?/[\w-]+", a.path)
    if a.hostname != b.hostname or m is None:
        return False
    board = a.path[:m.start()].rstrip("/")       # /grafanalabs/jobs/6278 -> /grafanalabs
    # only the board this job hangs off: any other page (cookie settings, a newsletter) is not "closed"
    return b.path.rstrip("/") == board


GONE_STATUS = {400, 404, 410}
GONE_NET = re.compile(r"ERR_NAME_NOT_RESOLVED|ERR_ADDRESS_UNREACHABLE|ERR_CONNECTION_REFUSED|"
                      r"ERR_SSL_PROTOCOL_ERROR|ERR_CERT_COMMON_NAME_INVALID")
GONE_TEXT = re.compile(
    r"(?:job|position|posting|vacancy|role|opening)s? (?:is |has been |was )?(?:no longer (?:available|active|open)|"
    r"closed|expired|filled|removed|archived)|"
    r"no longer accepting applications|(?:is|are) not accepting applications|"
    r"(?:this|the) (?:job|position|posting|page) (?:you(?:'|’)re looking for |you are looking for )?"
    r"(?:does ?n[o’']t exist|could not be found|was not found|is no longer)|"
    r"\bpage not found\b|\b404\b.{0,40}not found|job not found|position has been filled|"
    r"вакансия (?:в архиве|закрыта|удалена|не найдена|больше не (?:доступна|актуальна))|"
    r"вакансия была (?:удалена|перенесена в архив)|страница не найдена|"
    r"работодатель (?:закрыл|снял) вакансию", re.I)

LOGIN_URL = re.compile(r"/(?:login|log-in|signin|sign-in|sign_in|auth(?:orize)?|account/login|sso)(?:[/?#]|$)", re.I)
# Sign-up pages count as sign-in walls: the worker never creates an account for the owner (seen 2026-12-05:
# a Hacker News job led to «Sign up to access the YC Application», and the e-mail was typed into it).
LOGIN_TEXT = re.compile(r"\b(?:sign in|log in|login|sign up|signup|register|create (?:an |your )?account)\b|"
                        r"войти|вход в (?:личный кабинет|аккаунт)|регистрац|зарегистрир|"
                        r"sign in to apply|log in to apply|войдите,? чтобы", re.I)
_PASSWORD = re.compile(r'<input[^>]+type=["\']?password', re.I)

COOKIE_DECLINE = re.compile(
    r"^(?:reject(?: all| optional| non-essential| additional)?(?: cookies)?|decline(?: all| optional)?(?: cookies)?|"
    r"deny(?: all)?|refuse(?: all)?|disagree|no,? thanks|"
    r"(?:allow |accept |use )?(?:only )?(?:strictly )?(?:necessary|essential|required)(?: cookies)?(?: only)?|"
    r"continue without accepting|"
    r"отклонить(?: все)?|отказаться|не принимать|"
    r"(?:принять |разрешить )?только (?:необходимые|обязательные|технические)(?: (?:cookies?|куки|файлы cookie))?)$",
    re.I)
COOKIE_SETTINGS = re.compile(r"^(?:cookie )?(?:settings|preferences|customi[sz]e|manage(?: (?:cookies|options|"
                             r"preferences|settings))?|more options|настро(?:йки|ить)(?: cookies?| куки)?)$", re.I)
COOKIE_SAVE = re.compile(r"^(?:save(?: (?:my )?(?:choices|preferences|settings))?|confirm(?: my)? (?:choices|"
                         r"selection)|сохранить(?: (?:настройки|выбор))?|подтвердить выбор)$", re.I)


def visible_text(html: str) -> str:
    """Text a person sees: no scripts, styles, templates or hidden nodes (translations live in scripts:
    "Резюме доставлено" in an i18n bundle is not a confirmation)."""
    html = re.sub(r"<(script|style|template|noscript)\b.*?</\1\s*>", " ", html, flags=re.S | re.I)
    html = re.sub(r"<([a-z0-9]+)\b[^>]*\b(?:hidden|aria-hidden=[\"']true[\"']|style=[\"'][^\"']*display:\s*none)"
                  r"[^>]*>.*?</\1\s*>", " ", html, flags=re.S | re.I)
    text = re.sub(r"<[^>]+>", " ", html)
    return " ".join(text.split())


def gone(status: int | None, text: str, error: str = "") -> str | None:
    """Why the posting is gone, or None."""
    if status in GONE_STATUS:
        return f"HTTP {status}"
    if error and GONE_NET.search(error):
        return GONE_NET.search(error).group(0)
    m = GONE_TEXT.search(text[:20000])
    return f"«{m.group(0)[:80]}»" if m else None


def login_wall(url: str, html: str, text: str, has_form: bool) -> bool:
    """A sign-in or sign-up page instead of the application: a login URL, or a password field. No
    application form asks for a password; one next to name and e-mail is an account being created."""
    parts = urlsplit(url)
    if LOGIN_URL.search(parts.path + ("?" + parts.query if parts.query else "")):
        return True
    return bool(_PASSWORD.search(html)) and (bool(LOGIN_TEXT.search(text[:5000])) or not has_form)
