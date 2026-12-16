"""How a Hacker News «Who is hiring» post wants the application (ADR 0047): a link to a form, or an e-mail.

Pure functions. A link wins over an address. An address is «plain» only when the post asks for nothing beyond a CV:
anything else (a subject line, answers, a sample of work) goes to the owner, who is never guessed for.
"""
from __future__ import annotations

import re
from html import unescape

ATS = re.compile(r"https?://(?:[\w-]+\.)*(?:greenhouse\.io|grnh\.se|lever\.co|ashbyhq\.com|recruitee\.com|"
                 r"workable\.com)/", re.I)
_HREF = re.compile(r'href="([^"]+)"', re.I)
_NOT_A_FORM = re.compile(r"^https?://(?:[\w-]+\.)*(?:ycombinator\.com|github\.com|linkedin\.com|youtube\.com)/", re.I)
_EMAIL = re.compile(r"[\w.+-]+@[\w-]+(?:\.[\w-]+)+")
_OBFUSCATED = re.compile(r"([\w.+-]+)\s*[\[(]\s*at\s*[\])]\s*([\w-]+(?:(?:\.|\s*[\[(]\s*dot\s*[\])]\s*)[\w-]+)+)",
                         re.I)
_APPLY = re.compile(r"\b(apply|applications?|resume|résumé|cv|send|e-?mail|reach|contact)\b", re.I)
_QUESTIONS_ONLY = re.compile(r"^\W*(questions?|press|support)\b", re.I)
_HN = re.compile(r"(please\s+)?(mention(ing)?|say you saw it on)\s+[\"']?(hn|hacker ?news)[\"']?", re.I)
_EXTRA = re.compile(r"subject|includ|answer|tell (us|me)|blurb|loom|github|portfolio|cover letter|code you|"
                    r"something you|mention|write|introduc|\bintro\b|why |link|must|based in|and any|:\s*$", re.I)


def _plain_text(html: str) -> str:
    return unescape(re.sub(r"<[^>]+>", "", re.sub(r"<p>|<br\s*/?>|<pre>", "\n", html or "", flags=re.I)))


def apply_target(comment_html: str) -> dict:
    """{"apply_url": ...}, {"apply_email": ..., "email_plain": bool} or {}."""
    paragraphs = re.split(r"<p>|<br\s*/?>", comment_html or "", flags=re.I)
    links = [(unescape(u), p) for p in paragraphs for u in _HREF.findall(p) if unescape(u).startswith("https://")]
    for url, _ in links:
        if ATS.match(url):
            return {"apply_url": url}
    for url, paragraph in links:
        if re.search(r"\bapply\b", _plain_text(paragraph), re.I) and not _NOT_A_FORM.match(url):
            return {"apply_url": url}
    found: dict[str, bool] = {}
    for line in _plain_text(comment_html).split("\n"):
        clear = _OBFUSCATED.sub(lambda m: f"{m[1]}@" + re.sub(r"\s*[\[(]\s*dot\s*[\])]\s*", ".", m[2]), line)
        if _QUESTIONS_ONLY.match(clear) or not _APPLY.search(clear):
            continue
        for address in _EMAIL.findall(clear):
            rest = _HN.sub("", _EMAIL.sub("", clear))
            address = address.rstrip(".").lower()
            found[address] = found.get(address, True) and not _EXTRA.search(rest)
    if len(found) != 1:                    # none, or several to choose from
        return {}
    address, plain = next(iter(found.items()))
    return {"apply_email": address, "email_plain": plain}
