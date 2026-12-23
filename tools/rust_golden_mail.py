"""Golden answers of the recruiter mail code that is ported to Rust (ADR 0049): e-mails, invitations, triage.

    uv run python tools/rust_golden_mail.py            # rewrite tests/fixtures/rust_golden_mail.json
    uv run python tools/rust_golden_mail.py --cases 5000 --out /tmp/big.json    # a larger run, not for the repo

`tests/test_rust_golden.py` fails when the Python code no longer gives these answers, and
`rust/crates/jobpipe-mail/tests/golden_mail.rs` when the Rust code does not. All mail is made up. Raw bytes are
stored as text, one character per byte. A wanted value of null means that Python raises.
"""
from __future__ import annotations

import argparse
import base64
import contextlib
import email.generator
import json
import random
import re
import smtplib
import sys
from datetime import UTC, datetime, timedelta
from email.header import Header
from email.utils import format_datetime
from pathlib import Path
from unittest import mock

from rust_golden import dump

from jobpipe.adapters.inbox import mail, smtp
from jobpipe.adapters.inbox.gmail_imap import parse_list
from jobpipe.domain.message import InMessage
from jobpipe.services import calendar as cal
from jobpipe.services import triage as tr
from jobpipe.services.llm_router import _InvalidOutput, _parse

REPO = Path(__file__).resolve().parents[1]
OUT = REPO / "tests" / "fixtures" / "rust_golden_mail.json"
SEED = 20261223
NOW = datetime(2026, 12, 7, 5, 30, tzinfo=UTC)
MSG_ID = "176500000000.77.1234567890"
BOUNDARY = "===============0123456789012345678=="


class FixedNow(datetime):
    @classmethod
    def now(cls, tz=None):
        return NOW if tz else NOW.replace(tzinfo=None)


@contextlib.contextmanager
def fixed():
    """Python's clock and random ids, held still."""
    def msgid(idstring=None, domain=None):
        return f"<{MSG_ID}@{domain}>"

    def boundary(cls, text=None):
        return BOUNDARY

    date = format_datetime(NOW.replace(tzinfo=None))
    with (mock.patch.multiple(mail, datetime=FixedNow, make_msgid=msgid),
          mock.patch.multiple(smtp, formatdate=lambda localtime: date, make_msgid=msgid),
          mock.patch.object(email.generator.Generator, "_make_boundary", classmethod(boundary))):
        yield


def latin(raw: bytes) -> str:
    return raw.decode("latin-1")


# --- made-up mail

NAMES = ["Aida", "Аида Тестова", "Dr. Ann", "Bob (HR)", '"Lee, Ann"', '"q\\"x"', "Jürgen", "=?utf-8?q?Zo=C3=AB?=",
         "=?windows-1251?B?wOjk4A==?=", "=?koi8-r?q?=E1=C9=C4=C1?=", "O'Neil", "Test Team @ Acme", "a.b", "A <x> B",
         "=?utf-8?q?a=2Cb?=", "=?utf-8?b?0JDQudC00LA=?= =?utf-8?b?INCi?=", "=?bad", "=?x-none?q?abc?=",
         "Recruiting | X"]
USERS = ["aida", "hr.team", "no-reply", "a+b", '"odd user"', "x..y", ".x", "x.", "Ü", "=?utf-8?q?ab?=", "a b", "(c)a"]
DOMAINS = ["example.com", "Mail.Example.ORG", "[10.0.0.1]", "[bad", "x y", "example.com.", ".com", "a@b", "пример.рф",
           "(c)example.com", "example . com"]
ADDR_BITS = ["<", ">", "@", ",", ";", ":", ".", "(", ")", '"', "\\", "[", "]", " ", "  ", "\t", "a", "bob",
             "x@example.com", "<y@example.com>", "Team:", "=?utf-8?q?h=C3=A9?=", "é", "(note)", "=?", "?=",
             "@example.com", "\r\n ", "''"]
WORDS = ["Interview", "invitation", "Приглашение", "на", "интервью", "Re:", "=?utf-8?q?Caf=C3=A9_au?=",
         "=?utf-8?B?0J/RgNC40LLQtdGC?=", "=?windows-1251?q?=CF=F0=E8=E2=E5=F2?=", "=?iso-8859-1?q?=E9t=E9?=",
         "=?utf-8?q?broken", "=?utf-8?x?abc?=", "=?utf-8*en?q?lang?=", "=?utf-8?b?YWI?=", "=?utf-8?b?Y?=",
         "=?utf-8?q?a b?=", "=?utf-8?q?a?=x", "x=?utf-8?q?a?=", "=?utf-8?q?=?=41?=", "=?q?", "?=", "ü", "€100", "C++",
         "\u00a0", "a\x1fb", "=?us-ascii?q?=E9?=", "=?utf-8?q?=E9?=", "=?utf-8?q??=", "=?utf-8?q?=0A?=",
         "=?koi8-r?B?8NLJ18XU?="]
DATES = ["Tue, 01 Dec 2026 10:00:00 +0500", "1 Dec 2026 10:00 +0000", "Tue, 1 Dec 26 10:00:00 GMT",
         "Dec 1 2026 10:00:00", "01-Dec-2026 10:00:00 EST", "Tue, 01 Dec 2026 10:00:00 -0000",
         "Tue,1 Dec 2026 10:00:00+0300", "", "Tue, 01 Dec 2026 10.30.15 MSK", "yesterday",
         "32 Dec 2026 10:00:00 +0000", "1 Dec 2026 25:00:00 +0000", "Tue, 01 Dec 2026 10:00:60 +0000",
         "1 December, 69 1:2:3 PDT", "10:00:00 1 Dec 2026", "1 Dec 1 10:00:00 +0000", "2026-12-01T10:00:00Z",
         "1 Dec 99999999999 10:00:00 +0000", "1 Dec 2026 10:00:00 +9999", "1 Dec 2026 10:00:00 (UTC)",
         "Tue, 01 Dec 2026 10:00:00 +0530 (IST)", "31 Dec 9999 23:00:00 -0500", "1 Dec +2026 1_0:00:00 0",
         "1 Dec, 2026 9:5", "Tue Dec  1 10:00:00 2026", "1 Dec 2026 10:00:00 +99999999999999999999",
         "1 дек 2026 10:00:00 +0000"]
IDS = ["<a1@example.com>", "<b2@mail.example.com>", "<x y@example.com>", "no-brackets@example.com", "<>",
       "<a@[1.2.3.4]>", " <c3@example.com> (note)", "<d4>", "<\"q\"@example.com>", "<a..b@example.com>",
       "<e5@example.com", "<é@example.com>", "<a@b@c>", "<=?utf-8?q?x?=@example.com>"]
CHARSETS = ["utf-8", "UTF8", "windows-1251", "cp1251", "koi8-r", "KOI8-U", "iso-8859-1", "iso-8859-5", "ISO_8859-15",
            "latin1", "us-ascii", "cp866", "windows-1252", "utf-16", "utf-16le", "mac-cyrillic", "x-unknown", "",
            "utf 8", "'utf-8'", "unicode-1-1-utf-8", "8859"]
TEXTS = ["Здравствуйте! Приглашаем вас на интервью.", "Hello Ann,\n\nThanks for applying.", "Ünïcödé €5 — ok",
         "x" * 90, "On Mon, 1 Dec 2026 at 10:00, Bob <b@example.com> wrote:", "> quoted", " > quoted too",
         "-----Original Message-----", "From: Bob", "---- Forwarded message ----",
         "пн, 1 дек. 2026 г. в 10:00, Имя <a@example.com>:", "", "вт, 2 декабря 2026 в 9:15, Аня:",
         "Your security code is 5652 9053.", "Код: X7k29QpA", "code: hello world 12",
         "This code is valid for 24 hours: 12-34-56",
         "https://example.com/jobs/1?utm=abc#x and http://example.com/a#b", "From here on", "= equals =",
         "trailing  ", "\t", "Best regards,", "--", ".", "a\rb"]
HTMLS = ["<p>Hello</p>", '<a href="https://example.com/j?x=1&amp;y=2">View <b>job</b></a>', "<a href=x>open", "<br>",
         "<a>none</a>", "<style>p{}</style>", "<li>one", "Привет&nbsp;мир", "<a href='a'><a href='b'>nested</a></a>",
         "&lt;tag&gt;", "<A HREF=C>c</A >", "<script>var a='<a href=q>'</script>",
         "<blockquote>&gt; old</blockquote>", '<a href="">empty</a>', "<a href>bare</a>"]
FILES = ["invite.ics", "INVITE.ICS", "cv.pdf", "Ünï.ics", "a;b.ics", 'q"x.ics', "встреча.ics", ""]


def words(r: random.Random, bits: list[str], n: int, sep: str = " ") -> str:
    return sep.join(r.choice(bits) for _ in range(r.randint(0, n)))


def coded(r: random.Random, text: str) -> str:
    """As mail programs write a header, or raw."""
    if r.random() < 0.4:
        return text
    charset = r.choice(["utf-8", "windows-1251", "koi8-r"])
    try:
        return Header(text, charset, maxlinelen=r.choice([40, 75])).encode(linesep=r.choice(["\n", "\r\n"]))
    except UnicodeError:
        return text


def an_address(r: random.Random) -> str:
    if r.random() < 0.6:
        name, addr = r.choice(NAMES), f"{r.choice(USERS[:4])}@{r.choice(DOMAINS[:2])}"
    else:
        name, addr = r.choice(NAMES), f"{r.choice(USERS)}@{r.choice(DOMAINS)}"
    return r.choice([addr, f"{name} <{addr}>", f"{name} <{addr}>", f"{name}<{addr}>", f"<{addr}>", f"{addr} ({name})",
                     f"{name} <@r.example,@s.example:{addr}>", f"{name} {addr}", f"{name} <{addr}",
                     f"Team: {addr}, <b@example.com>;", f"{name}: ;", f"{name} <>"])


def addresses(r: random.Random) -> str:
    if r.random() < 0.3:
        return words(r, ADDR_BITS, 9, "")
    return r.choice([", ", ",", " , ,", ";"]).join(an_address(r) for _ in range(r.choice([1, 1, 1, 2, 3])))


def param(r: random.Random, name: str, value: str) -> str:
    quoted = '"' + value.replace("\\", "\\\\").replace('"', '\\"') + '"'
    pct = "".join(chr(b) if chr(b).isalnum() and b < 128 else f"%{b:02X}" for b in value.encode())
    half = len(pct) // 2 if "%" not in pct else pct.find("%")
    return r.choice([
        f"; {name}={quoted}", f"; {name}={quoted}", f"; {name}={quoted}", f"; {name}={value}",
        f";{name.upper()} = {quoted}",
        f"; {name}*=utf-8''{pct}", f"; {name}*0={quoted}",
        f"; {name}*0*=utf-8''{pct[:half]};\r\n {name}*1*={pct[half:]}",
        f"; {name}*=\"utf-8''{pct}\"", f"; {name}", f"; {name}=", f"; {name}=\"{value}", f"; {name}*0=a; {name}*1=b",
        f"; {name}*={value}",
        f"; {name}*x={value}", f"; x=1; {name}={quoted} junk", f"; {name}*1=b; {name}*0=a", f";; {name}={quoted};",
        f"; {name}*='en'{pct}",
        f'; {name}="=?utf-8?q?{value}?="', f"; {name}={quoted}; {name}=other"])


def with_params(r: random.Random, value: str, params: dict[str, str]) -> str:
    out = value
    for name, v in params.items():
        out += param(r, name, v) if r.random() < 0.35 else f'; {name}="{v}"'
    return out


def a_leaf(r: random.Random) -> bytes:
    kind = r.choice(["plain", "plain", "html", "html", "calendar", "pdf", "odd"])
    charset = r.choice(CHARSETS[:9]) if r.random() < 0.7 else r.choice(CHARSETS)
    if kind == "html":
        text, ctype = words(r, HTMLS + TEXTS[:4], 6, "\n"), "text/html"
    elif kind == "calendar":
        text = "BEGIN:VCALENDAR\r\nSUMMARY:Интервью\r\nEND:VCALENDAR"
        ctype = r.choice(["text/calendar", "Text/Calendar", "application/ics"])
    elif kind == "pdf":
        text, ctype = "%PDF", "application/pdf"
    elif kind == "odd":
        text = words(r, TEXTS, 3, "\n")
        ctype = r.choice(["text", "text/", "/plain", "text/plain/x", "text / plain", "", "message/rfc822", "é/x",
                          "message/delivery-status", "TEXT/PLAIN", "text/enriched", "multipart/mixed"])
    else:
        text, ctype = words(r, TEXTS, 8, "\n"), "text/plain"
    try:
        raw = text.encode(charset or "utf-8", "replace")
    except LookupError:
        raw = text.encode(r.choice(["utf-8", "cp1251"]), "replace")
    cte = r.choice(["base64", "base64", "quoted-printable", "quoted-printable", "8bit", "7bit", "", "BASE64 ",
                    "Quoted-Printable (x)", "é", "binary"])
    if "base64" in cte.lower():
        raw = base64.encodebytes(raw)
        if r.random() < 0.3:
            raw = r.choice([raw.rstrip(b"=\n"), b"!" + raw, raw[:-3], raw.replace(b"\n", b" \r\n"), raw + b"tail",
                            b"@@@"])
    elif "quoted" in cte.lower():
        raw = b"".join(bytes([b]) if (32 < b < 127 and b != 61) or b in b" \n" else b"=%02X" % b for b in raw)
        if r.random() < 0.3:
            raw = r.choice([raw.replace(b"=", b"=\r\n=", 2), raw + b"=", raw + b"=4", raw.lower(), raw + b"= \nx",
                            raw + b"=zz=="])
    head = []
    if ctype or r.random() < 0.5:
        params = {"charset": charset} if charset or r.random() < 0.5 else {}
        if kind in ("calendar", "pdf", "odd") and r.random() < 0.5:
            params["name"] = r.choice(FILES)
        head.append(f"Content-Type: {with_params(r, ctype, params)}")
    if cte or r.random() < 0.2:
        head.append(f"Content-Transfer-Encoding: {cte}")
    if r.random() < 0.3:
        value = r.choice(["attachment", "inline", "attachment", "ATTACHMENT ", "x y", ""])
        params = {"filename": r.choice(FILES)} if r.random() < 0.7 else {}
        head.append(f"Content-Disposition: {with_params(r, value, params)}")
    if r.random() < 0.15:
        head.append("Content-ID: <root>")
    r.shuffle(head)
    return "".join(h + "\n" for h in head).encode("utf-8" if r.random() < 0.7 else "cp1251", "replace") + b"\n" + raw


def a_body(r: random.Random, depth: int = 0) -> bytes:
    if depth > 2 or r.random() < 0.35 + 0.15 * depth:
        return a_leaf(r)
    if r.random() < 0.08:
        return b"Content-Type: message/rfc822\n\n" + a_message(r, depth + 1)
    b = f"b{r.choice(['1', '2', '==x', ' y', '(z)'])}{depth if r.random() < 0.9 else ''}"
    params = {"boundary": b}
    kind = r.choice(["alternative", "mixed", "related", "alternative", "mixed", "digest", "Related", "report"])
    if kind.lower() == "related" and r.random() < 0.5:
        params["start"] = "<root>"
    ctype = f"multipart/{kind}"
    plain = "".join(f'; {k}="{v}"' for k, v in params.items())
    head = f"Content-Type: {with_params(r, ctype, params) if r.random() < 0.25 else ctype + plain}\n"
    if r.random() < 0.05:
        head = f"Content-Type: {ctype}\n"
    out = head.encode() + b"\n" + r.choice([b"", b"", b"preamble\n", b"\n"])
    for _ in range(r.randint(0 if r.random() < 0.1 else 1, 3)):
        out += f"--{b}{r.choice(['', '', '', ' ', '  x'])}\n".encode() + a_body(r, depth + 1)
        out += r.choice([b"\n", b"\n", b"\n\n", b""])
    return out + r.choice([f"--{b}--\n", f"--{b}--\n", f"--{b}--", "", f"--{b}\n", f"--{b}-- \nepilogue\n"]).encode()


def a_message(r: random.Random, depth: int = 0) -> bytes:
    head: list[str] = []

    def add(name: str, value: str, odds: float) -> None:
        if r.random() < odds:
            name = r.choice([name, name, name.lower(), name.upper()])
            head.append(f"{name}{r.choice([': ', ': ', ':', ':  '])}{value}\n")

    add("From", addresses(r) if r.random() < 0.5 else coded(r, an_address(r)), 0.95)
    add("To", addresses(r), 0.8)
    add("Cc", addresses(r), 0.3)
    add("To", addresses(r), 0.05)
    text = words(r, WORDS, 6, r.choice([" ", " ", "", "  ", "\n "]))
    add("Subject", coded(r, text) if r.random() < 0.5 else text, 0.95)
    add("Date", r.choice(DATES), 0.9)
    add("Message-ID", r.choice(IDS), 0.85)
    add("In-Reply-To", words(r, IDS, 2), 0.4)
    add("References", words(r, IDS, 4, r.choice([" ", "\r\n ", ""])), 0.4)
    add("Auto-Submitted", r.choice(["no", "auto-replied", "No", "", "auto-generated (x)"]), 0.15)
    add("Precedence", r.choice(["bulk", "list", "first-class", "Junk", "bulk "]), 0.15)
    add("List-Id", r.choice(["<list.example.com>", ""]), 0.1)
    r.shuffle(head)
    if r.random() < 0.08:
        head.insert(r.randint(0, len(head)), r.choice(["not a header\n", "From x Mon\n", ": no name\n",
                                                       " continued\n", "X Y: 1\n", "Bad\x01: 1\n", "\n"]))
    text = "".join(head).encode(r.choice(["utf-8", "utf-8", "cp1251", "koi8-r"]), "replace")
    raw = text + a_body(r, depth)
    if depth == 0:
        if r.random() < 0.3:
            raw = re.sub(rb"\r?\n", b"\r\n", raw)
        if r.random() < 0.05:
            raw = raw[: r.randint(0, len(raw))]
        if r.random() < 0.03:
            raw = raw.replace(b"\n", b"\r", 3)
    return raw


def charset_mail() -> list[bytes]:
    """Every byte in every single-byte set the Rust version knows."""
    sets = (REPO / "rust/crates/jobpipe-mail/src/charsets.txt").read_text(encoding="utf-8").splitlines()
    names = [ln.split("\t")[0].split()[-1] for ln in sets if "\t" in ln and not ln.startswith("#")]
    rows = b"|".join(bytes(range(a, a + 32)) for a in range(0x80, 0x100, 32))
    out = [f"Content-Type: text/plain; charset={n}\n\n".encode() + rows for n in names]
    for n in ("utf-8", "ascii", "utf-16", "utf-16-be", "utf-8-sig"):
        for text in (rows, b"\xef\xbb\xbfab", b"\xff\xfea\0b\0", b"\xfe\xff\0a", b"\xd8\x3d\xde\x00\x00",
                     b"a\xd8\0a\0\xdc", b"\xf0\x9f\x98", b"\xed\xa0\x80"):
            out.append(f"Content-Type: text/plain; charset={n}\n\n".encode() + text)
    return out


# --- the answers

def parsed(raw: bytes) -> dict | None:
    try:
        m = mail.parse_email(raw, body_chars=400)
    except Exception:
        return None
    out = {k: getattr(m, k) for k in ("ext_id", "ts", "from_addr", "from_name", "to", "subject", "text", "links",
                                      "in_reply_to", "references", "invites", "auto")}
    return {k: v for k, v in out.items() if v}


def mail_cases(r: random.Random, n: int) -> list[dict]:
    raws = [a_message(r) for _ in range(n)] + charset_mail()
    return [{"raw": latin(raw), "want": parsed(raw)} for raw in raws]


class Wire(smtplib.SMTP):
    """Takes what `send_message` would put on the wire."""

    def __init__(self):
        self.esmtp_features, self.taken = {}, None

    def ehlo_or_helo_if_needed(self):
        pass

    def sendmail(self, from_addr, to_addrs, msg, mail_options=(), rcpt_options=()):
        self.taken = {"from": from_addr, "to": to_addrs, "raw": latin(msg)}
        return {}


BODY_BITS = ["Hello Jane,", "", "Здравствуйте, Мария!", "From here on", ".", "..", "x" * 77, "y" * 78, "z" * 79,
             "é" * 40, "ж" * 60, "a = b", "trailing ", "w" * 76 + " ", "w" * 77 + "\t", "= " * 45, "—" * 27,
             "tab\there", "I would like to join Acme. " * 4, "Мой опыт: C++ и Rust. " * 6, "a\rb", "a\r\nb", "🛡" * 21,
             "\x0c", "\u2028x"]
SUBJECTS = ["C++ Engineer at Acme", "RE: x", "Ответ: собеседование", " re : y", "Разработчик C++ в Acme " * 3,
            "Hacker News: Engineer", "a" * 90, "long words here " * 7, "tab\tand  spaces", "",
            "Ünï cödé 'q' (x) <y>, z", "два\nряда", "café =?utf-8?q?x?= y",
            "Senior Software Engineer, Low Latency Trading Systems — Приглашение", "\u00a0nbsp ",
            "word " + "ж" * 50 + " end"]
FROMS = ["Alex Example", "Алекс Пример", "", "Alex, E", "A. Example", 'Al "x" E', "Алекс Пример " * 4,
         "Alex Example " * 7, "a\nb", "=?utf-8?q?x?=", "Jürgen (dev) Test", " Alex "]
TOS = ["jane@acme.example", "jobs@acme.example", "Jane <jane@acme.example>", "a@x.example, b@y.example",
       "мария@example.com", "no-at", "Мария Тест <maria@example.com>", "x" * 70 + "@example.com", "a@b@c", "",
       '"odd one"@example.com', "Team: a@x.example;", "a b@example.com"]
PDFS = ["cv.pdf", "Alex_Example_CV.pdf", "Резюме Алекс Пример.pdf", "a b (1).pdf", 'q"x\\.pdf', "", "x" * 80 + ".pdf",
        "Резюме " * 9 + ".pdf", "a;b=c.pdf"]


def writing(r: random.Random) -> tuple[dict, dict]:
    senders = ["alex@example.com"] * 5 + ["alex", "é@example.com", "a" * 40 + "@example.com"]
    args = {"from_name": r.choice(FROMS), "from_addr": r.choice(senders), "to_addr": r.choice(TOS),
            "subject": r.choice(SUBJECTS), "body": words(r, BODY_BITS, 14, "\n")}
    ids = [r.choice(IDS) for _ in range(r.randint(0, 6))]
    return args, {"in_reply_to": r.choice([*ids, None, ""]), "references": ids}


def written(args: dict, more: dict) -> dict:
    try:
        want = latin(mail.build_reply(**args, **more, now=NOW))
    except Exception:
        want = None
    return {**args, **more, "want": want}


def sent(r: random.Random, args: dict) -> dict:
    pdf = bytes(r.randrange(256) for _ in range(r.choice([0, 1, 57, 58, 90])))
    args = {**args, "pdf_name": r.choice(PDFS)}
    wire = Wire()
    with contextlib.suppress(Exception):
        wire.send_message(smtp.build_application(**args, pdf=pdf))
    return {**args, "pdf": latin(pdf), "want": wire.taken}


CODE_BITS = ["code", "Code:", "код", "Код подтверждения:", "is", "5652 9053", "5652-9053", "X7k29QpA", "123456",
             "48 21 07", "24 hours", "expires", "in 10 minutes", "A1 B2", "12345678901", "abcdef", "\n", "x" * 290,
             "decode", "1a-2b-3c-4d", "a1b2c3", "код5", "№12345", "12 34"]


def a_code(r: random.Random) -> dict:
    head = "Subject: Security code\nDate: Tue, 01 Dec 2026 13:32:00 +0000\nContent-Type: text/plain; charset=utf-8\n\n"
    raw = (head + words(r, CODE_BITS, 9)).encode()
    return {"raw": latin(raw), "want": mail.security_code(raw)}


def a_text(r: random.Random) -> dict:
    text = words(r, TEXTS, 8, r.choice(["\n", "\n", "\r\n", "\n\n\n"]))
    odd = ["<a href='//x' title=\"a>b\">", "&amp;copy", "&copy", "</a", "<a\n", "<!-- <a href=c>c</a> -->", "\n"]
    html = words(r, HTMLS + odd, 7, "")
    return {"text": text, "quoted": mail.strip_quoted(text), "tracked": mail.strip_tracking(text), "html": html,
            "links": mail.links_of(html)}


def a_list(r: random.Random) -> dict:
    flags = ["\\Sent", "\\Drafts", "\\All", "\\HasNoChildren", "\\sent", "\\Junk", "\\Noselect", "\\AllX"]
    seps = ['"/"', "NIL", '"."', "/", '""']
    names = ['"[Gmail]/Sent Mail"', "INBOX", '"[Gmail]/&BCcENQ-"', "Drafts ", "", "é", '"a"b"']
    lines = [f"({words(r, flags, 3)}){r.choice([' ', '  ', ''])}{r.choice(seps)} {r.choice(names)}"
             for _ in range(r.randint(0, 5))]
    return {"lines": lines, "want": parse_list([ln.encode() for ln in lines])}


ICS_TIMES = ["20261208T100000Z", "20261208T100000", "20261208", "20261208T1000Z", "20261208T1000",
             " 20261209T090000Z ", "20261201T250000", "20260229", "20260329T023000", "20261025T023000",
             "2026120T100000", "20261208T100060Z", "20261208T100000+05", "", "20261208t100000", "99990101T000000Z",
             "20261308T100000Z", "2026-12-08", "20261208T100000Zz", "20261208Z", "202612 8T100000"]
ICS_ZONES = ["", "", ";TZID=Europe/Berlin", ";TZID=\"America/New_York\"", ";TZID=W. Europe Standard Time",
             ";TZID=/x/Europe/Berlin", ";VALUE=DATE", ";TZID=europe/berlin", ";VALUE=DATE-TIME;TZID=Asia/Almaty",
             ";TZID=\"Eastern Standard Time\"", ";TZID=Europe", ";TZID=x/../UTC", ";TZID=/Asia/Tokyo",
             ";TZID=UTC", ";TZID=Etc/GMT+5", ";TZID=Europe//Berlin", ";TZID=Asia/Kolkata", ";TZID=Nowhere"]
ICS_LINES = ["SUMMARY:Interview\\, round 1", "SUMMARY;LANGUAGE=ru:Собеседование\\nв Acme ",
             "LOCATION:https://meet.google.com/abc-defg-hij", "LOCATION:Room 5",
             "DESCRIPTION:Join https://us02web.zoom.us/j/1?pwd=x\\, please",
             "DESCRIPTION:Long te\r\n xt with https://teams.micro\r\n\tsoft.com/l/1\\nnext", "UID:u1@example.com",
             "UID:", "STATUS:CONFIRMED", "STATUS:cancelled", "STATUS:CANCELLED ", "RRULE:FREQ=WEEKLY;COUNT=5",
             "summary:lower", "BEGIN:VALARM", "END:VALARM", "no colon", "X-A:b", "SUMMARY:a\\\\nb\\;c"]


RULE_DAYS = ["MO", "TU,TH", "MO,TU,WE,TH,FR", "SU", "2TU", "-1FR", "+1MO,3WE", "5SA", "XX", "0MO", "", "MO,,WE"]


def a_rule(r: random.Random) -> list[str]:
    """RRULE, EXDATE and RECURRENCE-ID lines: mostly what calendars write, sometimes nonsense."""
    freq = r.choice(["DAILY", "WEEKLY", "WEEKLY", "WEEKLY", "MONTHLY", "MONTHLY", "YEARLY", "HOURLY", "weekly"])
    parts = [f"FREQ={freq}"]
    for odds, name, values in (
            (0.4, "INTERVAL", ["1", "2", "3", "6", "0", "-1", "x", " 2"]),
            (0.5, "BYDAY", RULE_DAYS[:4] if freq.upper() == "WEEKLY" and r.random() < 0.8 else RULE_DAYS),
            (0.2, "BYMONTHDAY", ["1", "8", "31", "-1", "5,20", "a"]), (0.1, "BYMONTH", ["12", "3", "12,3"]),
            (0.2, "WKST", ["MO", "MO", "SU"]), (0.04, "BYSETPOS", ["1"]),
            (0.3, "COUNT", ["1", "2", "5", "40", "0", "-2", "many"]),
            (0.3, "UNTIL", ["20261220T100000Z", "20261215", "20270105T000000", "20200101", "20271231T235959Z",
                            "soon"])):
        if r.random() < odds:
            parts.append(f"{name}={r.choice(values)}")
    r.shuffle(parts)
    lines = ["RRULE:" + ";".join(parts) + r.choice(["", "", "", ";", ";X"])]
    if r.random() < 0.3:
        lines.append(r.choice(["EXDATE:20261215T100000Z", "EXDATE;TZID=Europe/Berlin:20261215T100000,20261222T100000",
                               "EXDATE:20261209T100000Z,,20261210T100000Z", "EXDATE;VALUE=DATE:20261215"]))
    if r.random() < 0.15:
        lines.append(r.choice(["RECURRENCE-ID:20261215T100000Z", "RECURRENCE-ID;TZID=Europe/Berlin:20261215T100000"]))
    return lines


OLD_TIMES = ["20250106T100000", "20230315T090000Z", "20261101T100000Z", "20240131", "20260228T093000",
             "20240229T080000", "20040105T100000Z", "20261110T233000"]


def mail_iso(t: datetime) -> str:
    return t.strftime("%Y-%m-%dT%H:%M:%SZ")


def an_ics(r: random.Random) -> dict:
    out = ["BEGIN:VCALENDAR", "VERSION:2.0"]
    good = r.random() < 0.6
    for _ in range(r.randint(1, 3)):
        lines = words(r, ICS_LINES, 5, "\0").split("\0")
        for name, odds in (("DTSTART", 0.95), ("DTEND", 0.8)):
            if r.random() < odds:
                zone = r.choice(ICS_ZONES[:5] if good else ICS_ZONES)
                time = r.choice(ICS_TIMES[:6] if good else ICS_TIMES)
                lines.append(f"{name}{zone}:{time}")
        if r.random() < 0.6:
            lines = [x for x in lines if not x.startswith(("DTSTART", "DTEND")) or r.random() < 0.1]
            zone, time = r.choice(ICS_ZONES[:5]), r.choice(OLD_TIMES + ICS_TIMES[:4])
            hour = f"T{r.randint(10, 23)}3000" if "T" in time else ""
            lines += [f"DTSTART{zone}:{time}", f"DTEND{zone}:{time[:8]}{hour}{'Z' if time.endswith('Z') else ''}"]
            lines += a_rule(r)
        r.shuffle(lines)
        out += ["BEGIN:VEVENT", *lines, r.choice(["END:VEVENT"] * 9 + [""])]
    if r.random() < 0.15:                    # one occurrence of a series is called off
        off = r.choice(["20261215T100000Z", "20261216T100000Z", "20270101T100000Z"])
        out += ["BEGIN:VEVENT", "UID:s", "DTSTART:20261201T100000Z", "RRULE:FREQ=DAILY;COUNT=30", "END:VEVENT",
                "BEGIN:VEVENT", "UID:s", f"RECURRENCE-ID:{off}", f"DTSTART:{off}", "STATUS:CANCELLED", "END:VEVENT"]
    text = r.choice(["\r\n", "\n"]).join([*out, "END:VCALENDAR", ""])
    tz = r.choice(["Asia/Almaty", "Europe/Berlin"])
    try:
        want = [[mail_iso(e.start), mail_iso(e.end), e.summary, e.location, e.url, e.uid]
                for e in cal.parse_ics(text, tz)]
    except Exception:
        want = None
    since = datetime(2026, r.choice([3, 10, 12]), r.randint(1, 28), 6, 30, tzinfo=UTC)
    try:
        busy = [[mail_iso(e.start), mail_iso(e.end), e.uid]
                for e in cal.busy_times(text, tz, since, since + timedelta(days=40))]
    except Exception:
        busy = None
    return {"ics": text, "tz": tz, "want": want, "since": mail_iso(since), "busy": busy}


def some_slots(r: random.Random) -> dict:
    now = datetime(2026, r.choice([3, 10, 12]), r.randint(1, 28), r.randint(0, 23), r.randint(0, 59), tzinfo=UTC)
    busy = []
    for _ in range(r.randint(0, 12)):
        start = now + timedelta(minutes=30 * r.randint(0, 500))
        busy.append(cal.Event(start, start + timedelta(minutes=r.choice([15, 30, 60, 90, 600, 2880]))))
    tz = r.choice(["Asia/Almaty", "Asia/Almaty", "Europe/Berlin", "Asia/Kolkata", "America/New_York", "UTC"])
    country, lang = r.choice([None, "", "XX", *cal.COUNTRY_TZ, "de"]), r.choice(["ru", "en"])
    slots = cal.free_slots(busy, now, tz=tz, their_tz=cal.COUNTRY_TZ.get((country or "").upper()))
    return {"busy": [[mail_iso(b.start), mail_iso(b.end)] for b in busy], "now": mail_iso(now), "tz": tz,
            "country": country, "lang": lang, "want": [mail_iso(s) for s in slots],
            "lines": cal.format_slots(slots, own_tz=tz, their_country=country, lang=lang)}


URLS = ["https://calendly.com/acme/30min.", "https://www.cal.com/x),", "see https://app.goodtime.io/a/b",
        "https://hubspot.com/meetings/x", "HTTPS://Calendly.com/A", "https://example.com/calendly.com/x",
        "https://calendly.com/", "https://meetings.hubspot.com/meetings/y"]

# Triage: phrases of each kind, so the patterns meet and overlap.
TRIAGE = ["Thank you for applying", "thanks for your interest", "We've received your application",
          "Unfortunately we will not be moving forward", "decided to proceed with other candidates",
          "we regret to inform you", "position has now been filled", "not selected", "invite you to an interview",
          "schedule a call", "book some time", "https://calendly.com/x/y", "availability for a call",
          "the next step is an interview", "К сожалению, мы не готовы", "приняли решение в пользу другого",
          "отказом по вашему отклику", "Приглашаем вас на собеседование", "согласовать время", "Спасибо за отклик",
          "Ваш отклик получен", "Could you share your CV?", "Please send us your resume", "пришлите резюме",
          "What is your notice period?", "When can you start?", "Do you need visa sponsorship?",
          "What are your salary\nexpectations?", "Какие у вас зарплатные ожидания?", "1. Where are you based?",
          "2) Do you hold a passport?", "- Any references?", "Why?", "• Есть ли у вас разрешение на работу?",
          "start your new date", "relocation package", "job alert", "новые вакансии", "Jobs for you",
          "We are hiring a C++ engineer", "the offer", "оффер", "FYI the office moves.", "\n", "\n\n", "!", ".",
          "How are you", "x" * 401 + "?", "собеседования", "Are you free tomorrow?!", "a?b?", "Will not be taking",
          "newsletter", "Ünïcode ı İ?"]
SENDERS = ["x@corp.example", "Noreply@hh.kz", "jobs@mail.hh.ru", "a@nothh.ru", "b@us.greenhouse-mail.io",
           "news@news.example", "", "no-domain", "friend@example.com"]
ANSWERS = ["invite", " Invite ", "SCREENING_QUESTION", "screening_question", "info_request", "rejection", "other",
           "maybe", "", None, 5, "screening question", "job_alert"]


def a_triage(r: random.Random) -> dict:
    text = words(r, TRIAGE, 6, r.choice([" ", ". ", "\n", "\n"]))
    urls = ["https://hh.kz/vacancy/1", "https://x.example/jobs/view/2", "https://x.example"]
    m = InMessage(channel="gmail", ext_id="<t@example.com>", ts="2026-12-01T00:00:00Z", from_addr=r.choice(SENDERS),
                  from_name="", text=text, subject=words(r, TRIAGE, 1), auto=r.random() < 0.3,
                  links=[(r.choice(urls), "") for _ in range(r.randint(0, 3))])
    alerts, ats, ignore = ["hh.kz", "HH.ru"], ["greenhouse-mail.io"], ["news.example", "friend@example.com"]
    asked = [*TRIAGE, "what IS your notice, period", "Invented?", "?!"]
    out = {"category": r.choice(ANSWERS), "questions": [r.choice(asked) for _ in range(r.randint(0, 4))],
           "topics": [r.choice(["visa", "offer", "salary", "references"]) for _ in range(r.randint(0, 2))],
           "summary": r.choice(["", "s", "ж" * 300])}
    if r.random() < 0.3:
        out[r.choice(list(out))] = r.choice([None, 3, "text", ["a", 1], ["q"] * 16, ["q"] * 14 + [1, 2], "s" * 301, {}])
    if r.random() < 0.1:
        del out[r.choice(list(out))]

    def show(t: tr.Triage | None) -> list | None:
        return t and [t.category, t.by, t.questions, sorted(t.topics), t.summary]

    try:
        llm = show(tr.check_llm(_parse(tr.TriageOut, json.dumps(out)), m))
    except _InvalidOutput as e:
        llm = str(e)
    related = tr.is_job_related(m, ats_domains=ats, alert_senders=alerts, linked=False, ignore=ignore)
    return {"m": {k: getattr(m, k) for k in ("from_addr", "subject", "text", "links", "auto")}, "answer": out,
            "related": related, "rules": show(tr.by_rules(m, alert_senders=alerts)), "fallback": show(tr.fallback(m)),
            "llm": llm}


def booking(r: random.Random) -> dict:
    text, links = words(r, URLS + TEXTS[:3], 5), [(r.choice(URLS), "") for _ in range(r.randint(0, 3))]
    return {"text": text, "links": links, "want": cal.booking_links(text, links)}


def build(cases: int = 70) -> dict:
    r = random.Random(SEED)
    few = range(cases // 3)
    with fixed():
        pairs = [writing(r) for _ in few]
        return {
            "mail": mail_cases(r, cases),
            "replies": [written(*p) for p in pairs],
            "applications": [sent(r, args) for args, _ in pairs[::2]],
            "codes": [a_code(r) for _ in few],
            "texts": [a_text(r) for _ in few],
            "folders": [a_list(r) for _ in range(cases // 10)],
            "ics": [an_ics(r) for _ in few],
            "slots": [some_slots(r) for _ in few],
            "booking": [booking(r) for _ in range(cases // 10)],
            "triage": [a_triage(r) for _ in range(cases)],
        }


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    ap.add_argument("--cases", type=int, default=70)
    ap.add_argument("--out", type=Path, default=OUT)
    args = ap.parse_args(argv)
    args.out.write_text(dump(build(args.cases)), encoding="utf-8", newline="\n")
    print(f"wrote {args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
