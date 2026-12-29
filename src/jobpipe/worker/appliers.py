"""Platform appliers driven by selectors in appliers.yaml (spec §9: selectors in config, not code).

One generic flow covers the hosted ATS forms and hh.kz:
  open -> optional clicks to reveal the form -> scan -> fill -> screenshot -> (on Approve) submit -> confirm.
A missing selector is a failure with a screenshot; nothing is retried blindly.
"""
from __future__ import annotations

import contextlib
import re
from collections.abc import Callable
from html import unescape
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import parse_qs, urljoin, urlsplit

import yaml
from pydantic import BaseModel, Field

from ..services.derive import _CONSENT, _MARKETING
from ..services.forms import FormField
from .page import Page
from .scan import scan_form
from .sitecheck import (
    CAPTCHA_REFUSED,
    CAPTCHA_TEXT,
    LIMIT_TEXT,
    ApplyError,
    BlockedError,
    GoneError,
    LoginRequired,
    blocked,
    captcha_kind,
    gone,
    left_the_job,
    login_wall,
    sign_in_instead,
    visible_text,
)

# Only checks a person has to solve. Invisible reCAPTCHA v3/Enterprise (Ashby, Greenhouse load it on every
# form) and Cloudflare's background script are not challenges: matching the word "captcha" stopped every
# Ashby form for nothing.
# Lever (Palantir) loads an invisible hCaptcha the same way. So: whole-page challenges by marker, and
# widgets only when a person can see them (in the real browser: a visible challenge frame).
DEFAULT_CAPTCHA = ["cf-challenge-running", "<title>Just a moment...</title>", "Подтвердите, что вы не робот"]
_WIDGET = re.compile(r'<div[^>]*class="[^"]*\b(g-recaptcha|h-captcha|cf-turnstile)\b[^"]*"[^>]*>', re.I)


class ApplierCfg(BaseModel):
    name: str
    # The platform's own profile (its sign-ins) is for these sites only; every other site opens in `open_profile`
    # (the owner, 2026-12-16: keep the signed-in profile for the sites that need it). Empty: one profile for all.
    login_hosts: list[str] = Field(default_factory=list)
    open_profile: str = ""
    url_suffix: str = ""                                          # appended to the job URL to reach the form
    reveal_clicks: list[str] = Field(default_factory=list)       # e.g. hh: the "Откликнуться" button
    form_html_selector: str | None = None                        # reserved: scan a sub-tree only
    submit: str                                                   # submit button selector
    submit_in_form: str = ""            # the application form's own button, preferred when it is there
    confirm_patterns: list[str] = Field(default_factory=list)    # regexes on the page HTML after submit
    confirm_selectors: list[str] = Field(default_factory=list)
    captcha_markers: list[str] = Field(default_factory=lambda: list(DEFAULT_CAPTCHA))
    settle_s: float = 2.0
    # generic: a job page without a form (a board, a careers page) is followed through its "Apply"
    # link, at most `follow_hops` times; a known ATS host then gets its form path appended.
    follow_apply_links: bool = False
    follow_hops: int = 2
    apply_link_text: str = r"\b(apply|apply now|apply for this (job|position|role)|submit application)\b|" \
                           r"откликнуться|подать заявку|отклик"
    host_suffixes: dict[str, str] = Field(default_factory=dict)  # "jobs.lever.co": "/apply"
    reveal_hidden_form: str = ""        # the button that shows a form kept hidden behind it (Recruitee)
    # hh: «Откликнуться» often sends the response at once, so the reveal clicks happen only when
    # submitting (never during a fill), and a page with no form fields is fine.
    click_on_submit: bool = False
    fields_optional: bool = False
    # hh response form (seen live 2026-12-13): the chosen resume is a card that opens a dropdown of
    # `label[role=option]` entries, each with a radio that has no name; a warning that stays collapsed to nothing
    # until the chosen resume is hidden from employers; «Добавить сопроводительное» and a letter textarea.
    # (2026-12-05 assumed radios named `resumeId`: there are none, and the empty list was reported as «every
    # resume is hidden» on every hh response for eight days.)
    resume_card: str | None = None                      # the chosen resume; a click opens the list
    resume_option: str | None = None                    # one resume in the opened list
    resume_title: str | None = None                     # its title, inside the card and inside an option
    resume_hidden_warning: str | None = None            # selector of "make the resume visible"
    letter_toggle: str | None = None                    # opens the letter field
    letter_input: str | None = None                     # the letter field
    login_selectors: list[str] = Field(default_factory=list)   # signed out: the owner has to sign in
    login_text: list[str] = Field(default_factory=list)        # the same, by the words on the screen (regexes)
    questions_selectors: list[str] = Field(default_factory=list)  # employer's test questions: by hand
    # Sent only when a fresh load of the page shows it as done (hh: «Отклик другим резюме» / «Чат», and the
    # «Откликнуться» button gone). A text or marker seen right after the click is not enough: on
    # 2026-12-04 ten hh responses were counted as sent and hh showed none.
    verify_by_reload: bool = False


class AppliersCfg(BaseModel):
    platforms: dict[str, ApplierCfg]


def load_appliers(path: Path) -> AppliersCfg:
    data = yaml.safe_load(path.read_text(encoding="utf-8")) or {}
    return AppliersCfg(platforms={k: ApplierCfg(name=k, **v) for k, v in (data.get("platforms") or {}).items()})


_CODE_PROMPT = re.compile(r"verification code (?:was|has been) sent|enter the \d+-character code|"
                          r"security code|код подтверждения", re.I)


# Seen after a successful submit on most sites, on top of each platform's own patterns.
DEFAULT_CONFIRM = [r"thank(?:s| you) for (?:your )?(?:applying|application|submitting|interest)",
                   r"application (?:has been |was )?(?:received|submitted|sent|complete)",
                   r"we(?:'|’)ve received your", r"successfully (?:submitted|applied)",
                   # their own entries, so that a job text with the plain wording does not switch them off
                   r"thank(?:s| you) (?:so|very) much for (?:your )?(?:applying|application)",
                   r"thank(?:s| you)(?: (?:so|very) much)? for taking the time to apply",
                   r"спасибо за (?:отклик|заявку)", r"отклик отправлен", r"резюме доставлено",
                   r"bedankt voor (?:je|jouw|uw) sollicitatie", r"dank für (?:deine|ihre) bewerbung",
                   r"merci (?:pour|de) votre candidature"]
_CONFIRM_URL = re.compile(r"confirm|thank|success|submitted|applied", re.I)
# A field error shown after the click: the site refused the form, nothing went out.
_FIELD_ERROR = re.compile(r'<[^>]+class="[^"]*(?:error|invalid)[^"]*"[^>]*>\s*([^<]{3,200}?)\s*<', re.I)
# The same, by the words: utility-class markup (class="text-red-500") does not say «error». Counted only when the words
# were not on the page before the click and the form is still there: the site handed it back.
_REFUSED_TEXT = [r"\bsomething went wrong\b[\s,.!:–—-]{0,4}(?:please,? )?try again",
                 r"\b(?:the )?(?:terms|conditions|privacy policy|privacy notice)\b[^.\n]{0,40}\bmust be accepted",
                 r"\b(?:you must|you need to|please) (?:accept|agree to) (?:the|our) (?:terms|conditions|privacy)"]
# A consent box the form does not mark as required, yet refuses to go without (arbeitnow, 2026-12: left empty, «The
# terms must be accepted»). Marked required here, so the VM answers it by its consent rule or asks the owner; a box
# about anything beyond this application (a newsletter, a talent pool) stays optional.
_TERMS = re.compile(r"\b(?:terms|conditions|privacy|data protection)\b", re.I)
_BEYOND = re.compile(r"newsletter|marketing|promotion|talent|future|other (?:jobs|roles|positions|openings)|optional|"
                     r"\bsms\b|whatsapp|e-?mails?\b|updates|partners", re.I)


def needs_consent(f: FormField) -> bool:
    return (f.kind == "checkbox" and _CONSENT.search(f.label) is not None and _TERMS.search(f.label) is not None
            and not _MARKETING.search(f.label) and not _BEYOND.search(f.label))


LETTER_KEY = "@letter"     # hh: the cover letter for the response popup, resolved like a form field


class _Links(HTMLParser):
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.links: list[tuple[str, str]] = []
        self._href: str | None = None
        self._text: list[str] = []

    def handle_starttag(self, tag, attrs):
        a = dict(attrs)
        if tag == "a" and a.get("href"):
            self._href, self._text = a["href"], [a.get("aria-label") or "", a.get("title") or ""]

    def handle_data(self, data):
        if self._href is not None:
            self._text.append(data)

    def handle_endtag(self, tag):
        if tag == "a" and self._href is not None:
            self.links.append((self._href, " ".join(" ".join(self._text).split())))
            self._href = None


# Fields a newsletter box does not ask: with a name and an e-mail, one of these makes it an application.
_APPLICATION_FIELD = re.compile(r"phone|mobile|telefon|телефон|linkedin|github|portfolio|website|resume|résumé|\bcv\b|"
                                r"curriculum|lebenslauf|резюме|cover letter|anschreiben|salary|gehalt|experience|"
                                r"erfahrung|notice period|start date|visa|authori[sz]|\bwhy\b", re.I)


def looks_like_application(fields: list[FormField]) -> bool:
    """An application form, not a board's newsletter box or a comment field: a file input for the CV, or a
    name and an e-mail field with something only an application asks. Name, e-mail and «may we contact you»
    is a newsletter: G-Research's footer box was filled instead of the Workday application (2026-12-13)."""
    if any(f.kind == "file" for f in fields):
        return True
    labels = [f.label.lower() for f in fields]
    has_email = any(f.kind == "email" or "mail" in lbl for f, lbl in zip(fields, labels, strict=True))
    has_name = any(re.search(r"name|naam|имя|фамили", lbl) for lbl in labels)
    return has_email and has_name and any(
        f.kind in ("textarea", "tel", "url") or _APPLICATION_FIELD.search(lbl)
        for f, lbl in zip(fields, labels, strict=True))


# Pages that ask for money (a board selling «Pro» access to apply): never followed, never filled.
PAYWALL = re.compile(r"billing|payment|checkout|subscri(?:be|ption)|pricing|payment_plan|/onboarding|premium|"
                     r"upgrade|/pro\b|_pro\b|оплат|подписк|тариф", re.I)


# The job board's own account pages: an "Apply" link there is a sign-up wall, not the employer's form
# (jobicy.com/my-profile, 10 failed on 2026-12-11).
ACCOUNT_PATH = re.compile(
    r"^/(?:my-)?(?:profile|account|login|log-in|signin|sign-in|register|signup|sign-up)(?:/|$)", re.I)
# Site chrome that says «Apply» but is not the job: the footer of every Hacker News page links «Apply to YC», YC's
# own startup application. With no apply link in a post the worker took it, typed the owner's e-mail into its
# sign-in and filed 7 applications (UNICEF, CERN, Tether ...) as «clicked, not confirmed» (2026-12-12).
NOT_THE_JOB = re.compile(r"^https?://(?:[\w-]+\.)*ycombinator\.com/apply(?:[/?#]|$)", re.I)


def is_paywall(url: str) -> bool:
    return bool(PAYWALL.search(url or ""))


def greenhouse_embed(opened: str, now: str) -> str | None:
    """A board job that lands on the company's own careers page with `?gh_jid=<id>` (seen live
    2026-12-05: arbeitnow -> optiver.com, the form hidden in a frame behind a cookie banner): the
    Greenhouse form itself. The board token is the company slug of the arbeitnow URL, which
    arbeitnow takes from the Greenhouse board (optiverus -> boards-api .../optiverus/jobs/<id> is 200)."""
    jid = parse_qs(urlsplit(now).query).get("gh_jid", [""])[0]
    m = re.search(r"arbeitnow\.[a-z.]+/jobs/companies/([\w-]+)/", opened or "")
    if not jid.isdigit() or m is None:
        return None
    return f"https://job-boards.greenhouse.io/embed/job_app?for={m.group(1)}&token={jid}"


def apply_link(html: str, base_url: str, text_pattern: str) -> str | None:
    """The page's "Apply" link (absolute http(s) URL), preferring one that leaves the page's site."""
    p = _Links()
    try:
        p.feed(html)
    except Exception:
        return None
    rx = re.compile(text_pattern, re.I)
    found = []
    for href, text in p.links:
        if not rx.search(text) or href.startswith(("#", "javascript:", "mailto:")):
            continue
        url = urljoin(base_url, href)
        parts = urlsplit(url)
        if parts.scheme in ("http", "https") and not is_paywall(url) and not NOT_THE_JOB.match(url):
            if parts.hostname == urlsplit(base_url).hostname and ACCOUNT_PATH.match(parts.path):
                continue
            found.append(url)
    if not found:
        return None
    here = urlsplit(base_url).hostname
    return next((u for u in found if urlsplit(u).hostname != here), found[0])


class Applier:
    def __init__(self, cfg: ApplierCfg, page: Page):
        self.cfg = cfg
        self.page = page
        self.letter: str | None = None
        self.job_title: str = ""
        # Which captcha the page showed last (`sitecheck.captcha_kind`): hcaptcha, recaptcha, turnstile, ...
        # The worker puts it in the heartbeat, the log and the result; None while no challenge was met.
        self.captcha_kind: str | None = None
        # Set by the worker: waits for the owner to pass a challenge that came up after the click (ADR 0036).
        # It gets a `poll()` that returns the current outcome; True = the challenge is gone, False = it is not.
        self.owner_solves: Callable[[Callable[[], str]], bool] | None = None

    def text(self) -> str:
        """What a person sees on the page (scripts and hidden nodes do not count)."""
        read = getattr(self.page, "visible_text", None)
        return read() if read is not None else visible_text(self.page.html())

    def _cookies(self) -> None:
        decline = getattr(self.page, "decline_cookies", None)
        if decline is not None:
            with contextlib.suppress(Exception):
                decline()

    def check_page(self) -> None:
        """A gone posting or a sign-in wall stops here, before anything is filled or clicked."""
        status = getattr(self.page, "last_status", None)
        why = gone(status, self.text())
        if why or left_the_job(getattr(self, "_opened_url", None), self.page.url()):
            raise GoneError(f"the posting is gone ({why or 'the site shows its job board instead'})")
        why = blocked(status, self.text())
        if why:
            raise BlockedError(f"the site refuses us ({why})")
        if self._signed_out():
            raise LoginRequired(f"sign in needed on {urlsplit(self.page.url()).hostname}")
        html = self.page.html()
        if login_wall(self.page.url(), html, self.text(), has_form=looks_like_application(scan_form(html))):
            raise LoginRequired(f"sign in needed on {urlsplit(self.page.url()).hostname}")

    def _signed_out(self) -> bool:
        """The site's own signs of a missing sign-in. The words count only while the page does not show the response
        as done: hh may ask for a phone next to one."""
        if any(self.page.exists(s) for s in self.cfg.login_selectors):
            return True
        return (bool(self.cfg.login_text) and any(re.search(p, self.text(), re.I) for p in self.cfg.login_text)
                and not any(self.page.exists(s) for s in self.cfg.confirm_selectors))

    def open(self, url: str) -> None:
        self._opened_url = url.rstrip("/") + self.cfg.url_suffix if self.cfg.url_suffix else url
        self.page.goto(url.rstrip("/") + self.cfg.url_suffix if self.cfg.url_suffix else url)
        self.page.wait(self.cfg.settle_s)
        self.check_page()
        for sel in ([] if self.cfg.click_on_submit else self.cfg.reveal_clicks):
            if not self.page.exists(sel):
                raise ApplyError(f"reveal selector not found: {sel}")
            self.page.click(sel)
            self.page.wait(self.cfg.settle_s)
        if self.cfg.follow_apply_links:
            self._follow_to_form()
            self._reveal_hidden_form()
            self.check_page()

    def _reveal_hidden_form(self) -> None:
        """A form already in the page but shown only after its «Apply» button (Recruitee): filled as it was,
        every field was skipped as hidden and reported empty (gravity9 and others, 2026-12-13)."""
        visible = getattr(self.page, "visible", None)
        if visible is None or not self.cfg.reveal_hidden_form:
            return
        fields = scan_form(self.page.html())
        if (not looks_like_application(fields)                    # a file input is often hidden in a shown form
                or any(visible(f.key) for f in fields if f.kind != "file")):
            return
        if visible(self.cfg.reveal_hidden_form):
            self.page.click(self.cfg.reveal_hidden_form)
            self.page.wait(self.cfg.settle_s)

    def _follow_to_form(self) -> None:
        """Board or careers page -> the employer's application form, through its "Apply" link."""
        for _ in range(self.cfg.follow_hops):
            if looks_like_application(scan_form(self.page.html())):
                return                          # not a newsletter box or a comment field: the real form
            href = apply_link(self.page.html(), self.page.url(), self.cfg.apply_link_text)
            if href is None:
                return                      # scan() reports "no form fields" with a screenshot
            host = (urlsplit(href).hostname or "").lower()
            suffix = next((s for h, s in self.cfg.host_suffixes.items() if host == h or host.endswith("." + h)), "")
            if suffix and not urlsplit(href).path.rstrip("/").endswith(suffix):
                href = href.split("?")[0].rstrip("/") + suffix
            self.page.goto(href)
            self.page.wait(self.cfg.settle_s)
            if is_paywall(self.page.url()):          # redirected to a payment page: stop, pay nothing
                raise ApplyError(f"the site wants payment to apply ({self.page.url()[:80]}): not applying")
            embed = greenhouse_embed(getattr(self, "_opened_url", ""), self.page.url())
            if embed and not looks_like_application(scan_form(self.page.html())):
                self.page.goto(embed)
                self.page.wait(self.cfg.settle_s)
                return

    def captcha(self) -> bool:
        """A challenge a person has to solve is on the page now; which one is kept in `captcha_kind`."""
        if not self._challenge_present():
            return False
        self._note_captcha()
        return True

    def _challenge_present(self) -> bool:
        visible = getattr(self.page, "challenge_visible", None)
        if visible is not None:                    # the real browser: what is on the screen counts,
            return visible()                       # and an already-solved widget is not a challenge
        html = self.page.html()                    # (headless scan / fake page: markers only)
        if any(m.lower() in html.lower() for m in self.cfg.captcha_markers):
            return True
        return any('data-size="invisible"' not in m.group(0).lower() for m in _WIDGET.finditer(html))

    def _note_captcha(self) -> str:
        """Which captcha is on the page, remembered in `self.captcha_kind`. The real browser answers from the
        challenge frame the person sees; a fake page or a wall with only words falls back to the page itself."""
        seen = getattr(self.page, "challenge_kind", None)
        kind = (seen() if seen is not None else None) or captcha_kind(self.page.html(), self.text())
        if kind == "unknown" and self.captcha_kind:
            kind = self.captcha_kind        # the page moved on between two looks (he passed it): keep what was seen
        self.captcha_kind = kind
        return kind

    def scan(self) -> list[FormField]:
        self._cookies()
        if self.cfg.click_on_submit:
            # hh: the vacancy page's own inputs (search, filters) are not the response; only the letter
            # for its popup is asked for, so the VM resolves it like any field (the tailored letter).
            return [FormField(key=LETTER_KEY, label="Cover letter", kind="textarea")] if self.cfg.letter_input else []
        fields = scan_form(self.page.html())
        self._form_url = self.page.url()          # submit happens on this page, or not at all
        reload = getattr(self.page, "reload", None)
        for attempt in range(10):                # single-page apps (Ashby) draw the form late
            if fields:
                break
            if attempt == 5 and reload is not None:
                reload()                         # still empty after ~12 s: load the page again once
                self.check_page()
            self.page.wait(2.5)
            fields = scan_form(self.page.html())
        if not fields and self.cfg.fields_optional:
            return []                                # hh: a response needs no form
        if not fields:
            raise ApplyError("no form fields found on the page")
        if self.cfg.follow_apply_links and not looks_like_application(fields):
            raise ApplyError("no form fields found on the page (only a sign-up or newsletter box)")
        for f in fields:
            if needs_consent(f):
                f.required = True
        read = getattr(self.page, "combobox_options", None)
        if read is not None:                     # options of list questions live only in the browser
            for f in fields:
                if f.kind == "combobox" and not f.options:
                    f.options = read(f.key)
        return fields

    def fill(self, fields: list[FormField], answers: list[dict], files: dict[str, str]) -> None:
        """answers: [{"key", "value"}] from the VM. `files` maps artifact values to local paths."""
        kinds = {f.key: f.kind for f in fields}
        labels = {f.key: f.label for f in fields}
        self._cookies()
        for a in answers:
            key, value = a["key"], a["value"]
            if key == LETTER_KEY:
                self.letter = value            # typed into the hh popup at submit time
                continue
            kind = kinds.get(key, "text")
            if kind == "file":
                local = files.get(value)
                if local is None:
                    raise ApplyError(f"no local file for {value}")
                self.page.upload(key, local)
            elif kind in ("select", "radio", "checkbox", "checkboxes", "combobox", "buttons"):
                try:
                    self.page.choose(key, value, kind)
                except LookupError as e:
                    raise ApplyError(f"{labels.get(key, key)}: {e}") from e
            elif kind == "date":
                self.page.fill(key, value)              # typed as MM/DD/YYYY, then the calendar closed
                close = getattr(self.page, "escape", None)
                if close is not None:
                    close()
            else:
                self.page.fill(key, value)

    def check_filled(self, fields: list[FormField], answers: list[dict]) -> None:
        """Every required field we had an answer for must hold it in the live page now (a list that
        did not take the choice, a file that did not attach): otherwise nothing is sent."""
        check = getattr(self.page, "empty_required", None)
        if check is None:
            return
        answered = {a["key"] for a in answers}
        empty = check([f for f in fields if f.required and f.key in answered])
        if empty:
            raise ApplyError("required fields still empty after filling: " + "; ".join(empty[:8]))

    def _submit_button(self) -> str:
        """The application form's own button first: arbeitnow's form sends with a plain «Apply», and the generic
        selector matched a search-filter button above it (HEERO, OPEN MIND, 2026-12-13)."""
        own = self.cfg.submit_in_form
        return own if own and self.page.exists(own) else self.cfg.submit

    def submit(self) -> bool:
        """Click submit. Returns True if a confirmation is seen afterwards."""
        if self.cfg.click_on_submit:
            return self._submit_by_reveal()
        button = self._submit_button()
        if not self.page.exists(button):
            self.check_page()                    # a closed job sent to the board, a block: say which
            raise ApplyError(f"submit selector not found: {button}")
        self._cookies()
        self._still_on_the_form()
        self._sendable(button)
        before = self.page.url()
        self._seen_before = {p for p in [*self.cfg.confirm_patterns, *DEFAULT_CONFIRM, *_REFUSED_TEXT]
                             if re.search(p, self.text(), re.I)}            # e.g. in the job's own text
        watch = getattr(self.page, "watch_validation", None)
        if watch is not None:
            watch()
        self.clicked = True                     # from here on the outcome is unknown, whatever raises
        self.page.click(button)
        left, owner_asked = 12, False
        while left:                             # one of the outcomes below, up to ~30 s
            left -= 1
            self.page.wait(self.cfg.settle_s + 0.5)
            outcome = self.outcome(before)
            if outcome == "captcha" and self.owner_solves is not None and not owner_asked:
                # The click itself brought a challenge up (Lever's hCaptcha, forms behind arbeitnow). Only a person
                # passes it: the owner gets the window and the page sends the form itself when he is done (ADR 0036).
                owner_asked = True
                if self.owner_solves(lambda: self.outcome(before)):
                    left = 12                   # passed: the site now takes the form, give it its usual ~30 s
                    continue
            if outcome == "confirmed":
                return True
            if outcome == "code":
                return False
            if outcome == "unknown":
                continue
            self.rejected = True                # every other outcome: the site did not take it
            raise self._last_error
        if self._held_by_captcha():
            kind = self._note_captcha()
            self.rejected = True
            raise ApplyError(f"captcha or bot check after the click ({kind}): the check gave no token and showed no "
                             "challenge, so the form was never posted: nothing went out")
        return False

    def _sendable(self, button: str) -> None:
        """Would the browser send this form? One with an empty or invalid field it only answers with a tooltip, which
        is not in the page: the click ended as «not confirmed» though nothing was posted (a form that read the CV
        and cleared the name and e-mail typed before, 2026-12). Not clicked at all then."""
        check = getattr(self.page, "invalid_fields", None)
        bad = check(button) if check is not None else []
        if any(empty for _, empty in bad):
            raise ApplyError("required fields still empty right before the click: "
                             + "; ".join(name for name, _ in bad[:8]))
        if bad:
            raise ApplyError("the form was refused: not a valid value in " + ", ".join(name for name, _ in bad[:8])
                             + " (nothing was pressed)")

    def _handed_back(self, text: str, html: str) -> str | None:
        """The form is still there and says, in words that came with the click, that it was not taken."""
        if not looks_like_application(scan_form(html)):
            return None                             # the form is gone: it may have been taken before the page broke
        seen_before = getattr(self, "_seen_before", set())
        found = (re.search(p, text, re.I) for p in _REFUSED_TEXT if p not in seen_before)
        return next((" ".join(m.group(0).split()) for m in found if m), None)

    def _held_by_captcha(self) -> bool:
        """The looks ran out with nothing on the screen. Lever's click only asks its hCaptcha for a token and posts the
        form when one arrives, so a token field that is still empty means nothing was posted (Palantir, 2026-12-13:
        two forms unchanged after the click, the CV still attached, no challenge). A token that is there, or a page
        without the field, stays an unknown outcome."""
        read = getattr(self.page, "eval_json", None)
        if read is None:
            return False
        try:
            return read("(document.getElementById('hcaptchaResponseInput') || {}).value") == ""
        except Exception:
            return False

    def _still_on_the_form(self) -> None:
        """Never press a submit button on another page: a cookie link once led from Stripe's job page to its
        cookie settings, where the submit selector matched the newsletter's «Continue» (2026-12-05)."""
        here = self.page.url()
        scanned = getattr(self, "_form_url", None)
        moved = scanned is not None and urlsplit(here)._replace(fragment="") != urlsplit(scanned)._replace(fragment="")
        if moved or not looks_like_application(scan_form(self.page.html())):
            if sign_in_instead(here, self.text()):      # the owner is needed: one 🔑 a day per site, not a failure
                raise LoginRequired(f"sign in needed on {urlsplit(here).hostname}")
            raise ApplyError(f"not on the application form any more ({here[:80]}): nothing was pressed")
        self.check_page()                         # a sign-up or sign-in page in its place stops here too

    def outcome(self, before: str | None = None) -> str:
        """After the click: confirmed | code | form_error | captcha | captcha_refused | blocked | gone | login |
        unknown. Each platform's own success signs come from appliers.yaml (confirm_patterns / confirm_selectors);
        the rest is common."""
        if self.confirmed(before):
            return "confirmed"
        if self.asks_for_code():
            return "code"
        text = self.text()
        why = blocked(getattr(self.page, "last_status", None), text)
        if why:
            self._last_error = BlockedError(f"the site refused the application ({why})")
            return "blocked"
        why = gone(None, text)
        if why or left_the_job(getattr(self, "_opened_url", None), self.page.url()):
            self._last_error = GoneError(f"the posting is gone ({why or 'the site shows its job board instead'})")
            return "gone"
        html = self.page.html()
        if login_wall(self.page.url(), html, text, has_form=looks_like_application(scan_form(html))):
            # The click opened an account step, not a sent application: Hacker News -> YC, where the typed
            # e-mail led to «Sign up to access the YC Application» (4 applications ended as «clicked, not
            # confirmed», 2026-12-12). The worker never creates an account: nothing went out, the owner signs in.
            self._last_error = LoginRequired(f"sign in needed on {urlsplit(self.page.url()).hostname}")
            return "login"
        visible = getattr(self.page, "challenge_visible", None)
        if CAPTCHA_TEXT.search(text) or (visible is not None and visible()):
            kind = self._note_captcha()
            self._last_error = ApplyError(f"captcha or bot check after the click ({kind}): nothing went out")
            return "captcha"
        m = CAPTCHA_REFUSED.search(text)
        if m:
            # No challenge to pass: the site refused the token of its own check (Lever's hCaptcha, which does not
            # trust an automated browser) and the form is back with its banner and the resume cleared. Waiting
            # in the window would hold the owner for nothing, and the click is not repeated.
            kind = self._note_captcha()
            self._last_error = ApplyError(f"captcha or bot check after the click ({kind}): the site refused the "
                                          f"token of its check («{m.group(0)}»), nothing went out")
            return "captcha_refused"
        m = LIMIT_TEXT.search(text)
        if m:                         # the company's own per-candidate limit: refused, nothing went out
            self._last_error = ApplyError(f"company application limit: «{m.group(0)}»")
            return "form_error"
        errors = self.form_errors()
        if errors:
            self._last_error = ApplyError("the form was refused: " + "; ".join(errors[:4]))
            return "form_error"
        said = self._handed_back(text, html)
        if said:
            self._last_error = ApplyError(f"the form was refused: {said}")
            return "form_error"
        read = getattr(self.page, "stopped_by_validation", None)
        stopped = read() if read is not None else []
        if stopped:
            self._last_error = ApplyError("the form was refused: the browser stopped the click at empty or invalid "
                                          f"fields ({', '.join(stopped[:8])}), nothing went out")
            return "form_error"
        return "unknown"

    def _submit_by_reveal(self) -> bool:
        """hh: «Откликнуться» opens a popup (resume choice, letter) or, with one resume, may send at once.
        Sent only when hh itself shows the response as done; a popup still open, a sign-in page or the
        employer's questions mean nothing went out."""
        if self.verified_on_page():
            return True                              # already responded to this vacancy
        sel = next((s for s in self.cfg.reveal_clicks if self.page.exists(s)), None)
        if sel is None:
            raise ApplyError(f"no response button: {', '.join(self.cfg.reveal_clicks)}")
        before = self.page.url()
        self._seen_before = {p for p in [*self.cfg.confirm_patterns, *DEFAULT_CONFIRM]
                             if re.search(p, self.text(), re.I)}
        self.clicked = True                          # from here on it may have gone out
        self.page.click(sel)
        for _ in range(8):
            self.page.wait(self.cfg.settle_s + 0.5)
            if self.page.exists(self.cfg.submit):    # the popup: nothing is sent until its own button
                self.clicked = False
                return self._popup_submit(before)
            stop = self._nothing_sent_yet()
            if stop is not None:
                self.clicked = False
                raise stop
            if self.confirmed(before):
                return self.verify()
        return False

    def verified_on_page(self) -> bool:
        """On the page as it is now: a done marker present and the response button gone."""
        done = any(self.page.exists(s) for s in self.cfg.confirm_selectors)
        button = any(self.page.exists(s) for s in self.cfg.reveal_clicks)
        return done and not button

    def verify(self) -> bool:
        """With verify_by_reload: load the page again and require it to show the response as done."""
        if not self.cfg.verify_by_reload:
            return True
        url = getattr(self, "_opened_url", None) or self.page.url()
        self.page.wait(2)
        self.page.goto(url)
        self.page.wait(self.cfg.settle_s)
        return self.verified_on_page()

    def _nothing_sent_yet(self) -> ApplyError | None:
        if "/account/login" in self.page.url() or self._signed_out():
            return LoginRequired("sign in to hh needed")
        if any(self.page.exists(s) for s in self.cfg.questions_selectors):
            return ApplyError("the employer asks test questions before the response: apply by hand")
        return None

    def _visible(self, selector: str | None) -> bool:
        if not selector:
            return False
        vis = getattr(self.page, "visible", None)
        return vis(selector) if vis is not None else self.page.exists(selector)

    def _choose_resume(self) -> None:
        """The resume closest to the job title; one hh hides from this employer is replaced by the next
        visible one (the owner's rule: never change a resume's visibility, use a visible resume)."""
        cfg = self.cfg
        labels = getattr(self.page, "option_labels", None)
        pick = getattr(self.page, "pick_option", None)
        if not (cfg.resume_card and cfg.resume_option and cfg.resume_title) or labels is None or pick is None:
            if self._visible(cfg.resume_hidden_warning):
                raise ApplyError("hh: the chosen resume is hidden from employers and no other can be chosen")
            return
        if not self.page.exists(cfg.resume_card):
            # Not «hidden»: the form has no resume to choose from at all (hh changed its markup). This used to
            # be reported as «every resume is hidden» (2026-12-05 to 12-13), which sent the owner to hh's settings.
            raise ApplyError("hh: the response form shows no resume to choose (the page markup changed?) — not sent")
        titles = labels(cfg.resume_card, cfg.resume_option, cfg.resume_title)
        if not titles:                                    # the card opens no list: one resume, take it as it is
            if self._visible(cfg.resume_hidden_warning):
                raise ApplyError("hh: the only resume is hidden from employers (visibility) — not sent")
            return
        for i in rank_resumes(titles, self.job_title):
            shown = pick(cfg.resume_card, cfg.resume_option, cfg.resume_title, i)
            if titles[i] not in shown:                    # the choice did not take: never send with another resume
                raise ApplyError(f"hh: could not choose the resume «{titles[i]}», the form shows «{shown}» — not sent")
            if not self._visible(cfg.resume_hidden_warning):
                self.resume = titles[i]
                return
        raise ApplyError("hh: every resume is hidden from employers (visibility) — not sent")

    def _popup_submit(self, before: str) -> bool:
        self._choose_resume()
        if self.letter and self.cfg.letter_input:
            if not self._visible(self.cfg.letter_input) and self.cfg.letter_toggle and self.page.exists(
                    self.cfg.letter_toggle):
                self.page.click(self.cfg.letter_toggle)
                self.page.wait(1)
            if self._visible(self.cfg.letter_input):
                self.page.fill(self.cfg.letter_input, self.letter)
        self.clicked = True
        self.page.click(self.cfg.submit)
        left, owner_asked = 8, False
        while left:
            left -= 1
            self.page.wait(self.cfg.settle_s + 0.5)
            popup_open = self._visible(self.cfg.submit)
            if self.confirmed(before) and not popup_open:
                return self.verify()
            if CAPTCHA_TEXT.search(self.text()):          # only a person passes it: the owner, or nothing is sent
                self.captcha_kind = "unknown"
                if self.owner_solves is not None and not owner_asked:
                    owner_asked = True
                    if self.owner_solves(lambda: "captcha" if CAPTCHA_TEXT.search(self.text()) else "unknown"):
                        left = 8
                        continue
                self.rejected = True
                raise ApplyError("captcha or bot check after the click (hh picture captcha): nothing went out")
            if popup_open and left in (4, 0):
                errors = self.form_errors()
                if errors:                            # the popup refused it: nothing went out
                    self.rejected = True
                    raise ApplyError("hh refused the response: " + "; ".join(errors[:3]))
        return False

    def form_errors(self) -> list[str]:
        """The errors the page shows after the click: elements marked error/invalid whose text a person can read.
        Lever keeps «File exceeds the maximum upload size of 100MB» in every form, hidden until a file is too
        big; the markup alone made it the reason a form was «refused» for a 20 KB CV (Palantir, 2026-12-13),
        when the site had refused the hCaptcha token."""
        shown = " ".join(unescape(self.text()).split()).casefold()     # case: CSS may upper-case what is on the screen
        found: list[str] = []
        for m in _FIELD_ERROR.finditer(self.page.html()):
            text = " ".join(unescape(m.group(1)).split())
            if text and not text.startswith(("{", ".", "#")) and text not in found:
                found.append(text)
        if not shown:                                   # the page text could not be read: the markup is all there is
            return found
        return [t for t in found if t.casefold() in shown]

    def asks_for_code(self) -> bool:
        """After the click the site wants a code from the owner's e-mail "to confirm you're a human"
        (Greenhouse). A bot check: the owner types it, the worker never reads the mailbox for it."""
        # What is on the screen only: hh ships «код подтверждения» in every page's translations.
        return bool(_CODE_PROMPT.search(self.text()))

    def enter_code(self, code: str) -> None:
        """Type the owner's code into the code boxes (one box per character, or one field) and submit."""
        boxes = getattr(self.page, "code_boxes", None)
        if boxes is None:
            raise ApplyError("this page cannot take a code")
        boxes(code)
        self.page.wait(1)
        if self.page.exists(self.cfg.submit):
            self.page.click(self.cfg.submit)

    def confirmed(self, before_url: str | None = None) -> bool:
        """Visible confirmation only: text a person can read or a done-marker element. Strings in scripts
        (hh ships its translations, «Резюме доставлено» included, in the page) never count."""
        html = self.text()
        seen_before = getattr(self, "_seen_before", set())
        if any(re.search(p, html, re.I) for p in [*self.cfg.confirm_patterns, *DEFAULT_CONFIRM]
               if p not in seen_before):
            return True
        url = self.page.url()
        if before_url and url != before_url and _CONFIRM_URL.search(url):
            return True
        return any(self.page.exists(s) for s in self.cfg.confirm_selectors)


def rank_resumes(titles: list[str], job_title: str) -> list[int]:
    """Resume indexes, the best match for the job title first (shared words), page order on a tie."""
    words = set(re.findall(r"[\w+#]+", job_title.lower()))
    score = [len(words & set(re.findall(r"[\w+#]+", t.lower()))) for t in titles]
    return sorted(range(len(titles)), key=lambda i: (-score[i], i))
