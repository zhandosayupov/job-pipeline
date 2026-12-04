"""Platform appliers driven by selectors in appliers.yaml (spec §9: selectors in config, not code).

One generic flow covers the hosted ATS forms and hh.kz:
  open -> optional clicks to reveal the form -> scan -> fill -> screenshot -> (on Approve) submit -> confirm.
A missing selector is a failure with a screenshot; nothing is retried blindly.
"""
from __future__ import annotations

import re
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import urljoin, urlsplit

import yaml
from pydantic import BaseModel, Field

from ..services.forms import FormField
from .page import Page
from .scan import scan_form

# Only checks a person has to solve. Invisible reCAPTCHA v3/Enterprise (Ashby, Greenhouse load it on every
# form) and Cloudflare's background script are not challenges: matching the word "captcha" stopped every
# Ashby form for nothing.
# Lever (Palantir) loads an invisible hCaptcha the same way. So: whole-page challenges by marker, and
# widgets only when a person can see them (in the real browser: a visible challenge frame).
DEFAULT_CAPTCHA = ["cf-challenge-running", "<title>Just a moment...</title>", "Подтвердите, что вы не робот"]
_WIDGET = re.compile(r'<div[^>]*class="[^"]*\b(g-recaptcha|h-captcha|cf-turnstile)\b[^"]*"[^>]*>', re.I)


class ApplierCfg(BaseModel):
    name: str
    url_suffix: str = ""                                          # appended to the job URL to reach the form
    reveal_clicks: list[str] = Field(default_factory=list)       # e.g. hh: the "Откликнуться" button
    form_html_selector: str | None = None                        # reserved: scan a sub-tree only
    submit: str                                                   # submit button selector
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
    # hh: «Откликнуться» often sends the response at once, so the reveal clicks happen only when
    # submitting (never during a fill), and a page with no form fields is fine.
    click_on_submit: bool = False
    fields_optional: bool = False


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
                   r"спасибо за (?:отклик|заявку)", r"отклик отправлен", r"резюме доставлено"]
_CONFIRM_URL = re.compile(r"confirm|thank|success|submitted|applied", re.I)
# A field error shown after the click: the site refused the form, nothing went out.
_FIELD_ERROR = re.compile(r'<[^>]+class="[^"]*(?:error|invalid)[^"]*"[^>]*>\s*([^<]{3,200}?)\s*<', re.I)


class ApplyError(Exception):
    pass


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


def looks_like_application(fields: list[FormField]) -> bool:
    """An application form, not a board's newsletter box or a comment field: a file input for the CV,
    or both a name and an e-mail field."""
    if any(f.kind == "file" for f in fields):
        return True
    labels = [f.label.lower() for f in fields]
    has_email = any(f.kind == "email" or "mail" in lbl for f, lbl in zip(fields, labels, strict=True))
    has_name = any("name" in lbl for lbl in labels)
    return has_email and has_name


# Pages that ask for money (a board selling «Pro» access to apply): never followed, never filled.
PAYWALL = re.compile(r"billing|payment|checkout|subscri(?:be|ption)|pricing|payment_plan|/onboarding|premium|"
                     r"upgrade|/pro\b|_pro\b|оплат|подписк|тариф", re.I)


def is_paywall(url: str) -> bool:
    return bool(PAYWALL.search(url or ""))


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
        if urlsplit(url).scheme in ("http", "https") and not is_paywall(url):
            found.append(url)
    if not found:
        return None
    here = urlsplit(base_url).hostname
    return next((u for u in found if urlsplit(u).hostname != here), found[0])


class Applier:
    def __init__(self, cfg: ApplierCfg, page: Page):
        self.cfg = cfg
        self.page = page

    def open(self, url: str) -> None:
        self.page.goto(url.rstrip("/") + self.cfg.url_suffix if self.cfg.url_suffix else url)
        self.page.wait(self.cfg.settle_s)
        for sel in ([] if self.cfg.click_on_submit else self.cfg.reveal_clicks):
            if not self.page.exists(sel):
                raise ApplyError(f"reveal selector not found: {sel}")
            self.page.click(sel)
            self.page.wait(self.cfg.settle_s)
        if self.cfg.follow_apply_links:
            self._follow_to_form()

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

    def captcha(self) -> bool:
        visible = getattr(self.page, "challenge_visible", None)
        if visible is not None:                    # the real browser: what is on the screen counts,
            return visible()                       # and an already-solved widget is not a challenge
        html = self.page.html()                    # (headless scan / fake page: markers only)
        if any(m.lower() in html.lower() for m in self.cfg.captcha_markers):
            return True
        return any('data-size="invisible"' not in m.group(0).lower() for m in _WIDGET.finditer(html))

    def scan(self) -> list[FormField]:
        if self.cfg.click_on_submit:
            return []          # hh: the vacancy page's own inputs (search, filters) are not the response
        fields = scan_form(self.page.html())
        for _ in range(5):                       # single-page apps (Ashby) draw the form late
            if fields:
                break
            self.page.wait(2.5)
            fields = scan_form(self.page.html())
        if not fields and self.cfg.fields_optional:
            return []                                # hh: a response needs no form
        if not fields:
            raise ApplyError("no form fields found on the page")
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
        for a in answers:
            key, value = a["key"], a["value"]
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

    def submit(self) -> bool:
        """Click submit. Returns True if a confirmation is seen afterwards."""
        if self.cfg.click_on_submit:
            return self._submit_by_reveal()
        if not self.page.exists(self.cfg.submit):
            raise ApplyError(f"submit selector not found: {self.cfg.submit}")
        before = self.page.url()
        self._seen_before = {p for p in [*self.cfg.confirm_patterns, *DEFAULT_CONFIRM]
                             if re.search(p, self.page.html(), re.I)}       # e.g. in the job's own text
        self.clicked = True                     # from here on the outcome is unknown, whatever raises
        self.page.click(self.cfg.submit)
        for _ in range(8):                      # a confirmation, a code prompt or field errors: up to ~20 s
            self.page.wait(self.cfg.settle_s + 0.5)
            if self.confirmed(before):
                return True
            if self.asks_for_code():
                return False
            errors = self.form_errors()
            if errors:
                self.rejected = True            # the site refused the form: nothing went out
                raise ApplyError("the form was refused: " + "; ".join(errors[:4]))
        return False

    def _submit_by_reveal(self) -> bool:
        """hh: «Откликнуться» (maybe the response itself), then the popup's submit when one opens."""
        if self.confirmed():
            return True                              # already responded to this vacancy
        sel = next((s for s in self.cfg.reveal_clicks if self.page.exists(s)), None)
        if sel is None:
            raise ApplyError(f"no response button: {', '.join(self.cfg.reveal_clicks)}")
        before = self.page.url()
        self._seen_before = {p for p in [*self.cfg.confirm_patterns, *DEFAULT_CONFIRM]
                             if re.search(p, self.page.html(), re.I)}
        self.clicked = True                          # from here on it may have gone out
        self.page.click(sel)
        for _ in range(8):
            self.page.wait(self.cfg.settle_s + 0.5)
            if self.confirmed(before):
                return True
            if self.page.exists(self.cfg.submit):    # a popup: covering letter / resume choice
                self.page.click(self.cfg.submit)
                self.page.wait(self.cfg.settle_s)
                return self.confirmed(before)
        return False

    def form_errors(self) -> list[str]:
        out = []
        for m in _FIELD_ERROR.finditer(self.page.html()):
            text = " ".join(m.group(1).split())
            if text and not text.startswith(("{", ".", "#")) and text not in out:
                out.append(text)
        return out

    def asks_for_code(self) -> bool:
        """After the click the site wants a code from the owner's e-mail "to confirm you're a human"
        (Greenhouse). A bot check: the owner types it, the worker never reads the mailbox for it."""
        return bool(_CODE_PROMPT.search(self.page.html()))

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
        html = self.page.html()
        seen_before = getattr(self, "_seen_before", set())
        if any(re.search(p, html, re.I) for p in [*self.cfg.confirm_patterns, *DEFAULT_CONFIRM]
               if p not in seen_before):
            return True
        url = self.page.url()
        if before_url and url != before_url and _CONFIRM_URL.search(url):
            return True
        return any(self.page.exists(s) for s in self.cfg.confirm_selectors)
