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
                          r"verify (?:that )?you are (?:a )?human|подтвердите, что вы не робот|"
                          # hh draws its own picture captcha over the response popup (2026-12-14)
                          r"подтвердить,\s+что\s+вы\s+не\s+робот,\s+введите\s+текст\s+с\s+картинки", re.I)
# The click ran the site's captcha without a challenge on the screen, the site checked the token it produced and
# refused it: the form comes back with a banner and nothing to solve (Lever, Palantir 2026-12-05, 06 and 13:
# «There was an error verifying your application. Please try again.»).
CAPTCHA_REFUSED = re.compile(r"error verifying your application", re.I)

# Which check it is, from a challenge frame's URL or from the page. First match wins: the page-wide Cloudflare
# interstitial before the widgets (it embeds Turnstile too), Turnstile before the generic Cloudflare frame URL.
CAPTCHA_KINDS: tuple[tuple[str, re.Pattern[str]], ...] = tuple((kind, re.compile(rx, re.I)) for kind, rx in (
    ("cloudflare", r"cf-challenge-running|<title>Just a moment\.\.\.</title>|Checking your browser before"),
    ("turnstile", r"cf-turnstile|challenges\.cloudflare\.com/\S*turnstile"),
    ("hcaptcha", r"hcaptcha|h-captcha"),
    ("recaptcha", r"recaptcha"),
    ("smartcaptcha", r"smartcaptcha|smart-captcha"),
    ("arkose", r"arkoselabs|funcaptcha"),
    ("geetest", r"geetest"),
    ("datadome", r"captcha-delivery\.com|datadome"),
    ("perimeterx", r"px-captcha|perimeterx"),
))


def captcha_kind(*where: str) -> str:
    """Which captcha a challenge is: `hcaptcha`, `recaptcha` (Google), `turnstile`, `cloudflare` (the «Just a
    moment» page), `smartcaptcha` (Yandex), `arkose`, `geetest`, `datadome`, `perimeterx`, or `unknown` when only
    the wording says «verify you are human». `where`: a challenge frame's URL, the page's HTML, its visible text,
    most trusted first: a page may carry an invisible widget of another kind (Ashby loads reCAPTCHA, Lever an
    hCaptcha) next to the challenge, so the frame the person sees is asked before the page. Best effort."""
    for source in where:
        for kind, rx in CAPTCHA_KINDS:
            if rx.search(source or ""):
                return kind
    return "unknown"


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
    # Greenhouse marks a closed job this way, also on the embed form (-> /embed/job_board?for=x&error=true):
    # the board's job-alert box was filled and «submit selector not found» reported (2026-12-13).
    host = b.hostname or ""
    if (host == "greenhouse.io" or host.endswith(".greenhouse.io")) and "error=true" in b.query.split("&"):
        return True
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
    r"(?:allow |accept |use |agree to )?(?:only )?(?:strictly )?"
    r"(?:necessary|essential|required)(?: cookies)?(?: only)?|"
    r"continue without accepting|"
    # Dutch, German and French banners (Recruitee's «Agree to necessary» and its translations, 2026-12-14)
    r"(?:alleen )?(?:het )?noodzakelijke(?: cookies)?(?: accepteren| toestaan)|alleen noodzakelijke(?: cookies)?|"
    r"(?:alles )?weigeren|afwijzen|(?:alle )?ablehnen|nur (?:notwendige|erforderliche|essenzielle)(?: cookies)?"
    r"(?: akzeptieren| zulassen| erlauben)?|(?:den )?notwendigen zustimmen|(?:tout )?refuser|"
    r"continuer sans accepter|accepter (?:uniquement )?les (?:cookies )?(?:strictement )?nécessaires|"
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


ACCOUNT_URL = re.compile(r"/(?:my-profile|my-account|account|profile|dashboard|candidate)(?:[/?#]|$)", re.I)


def sign_in_instead(url: str, text: str) -> bool:
    """The apply link led to an account page that asks for a sign-in. jobicy.com/my-profile (2026-12-13: 26 failed
    applications in a day, each one a message): an e-mail field and no password, so login_wall() did not see it.
    Both signs are needed, the account URL and the sign-in words: a header's «Sign in» link alone is on every page."""
    return bool(ACCOUNT_URL.search(urlsplit(url).path)) and bool(LOGIN_TEXT.search(text[:5000]))


def login_wall(url: str, html: str, text: str, has_form: bool) -> bool:
    """A sign-in or sign-up page instead of the application: a login URL, or a password field. No
    application form asks for a password; one next to name and e-mail is an account being created."""
    parts = urlsplit(url)
    if LOGIN_URL.search(parts.path + ("?" + parts.query if parts.query else "")):
        return True
    return bool(_PASSWORD.search(html)) and (bool(LOGIN_TEXT.search(text[:5000])) or not has_form)
