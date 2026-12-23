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
import email.generator
import random
import re
import sys
from datetime import UTC, datetime
from email.header import Header
from pathlib import Path
from unittest import mock

from rust_golden import dump

from jobpipe.adapters.inbox import mail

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


def fixed():
    """Python's clock and random ids, held still."""
    return mock.patch.multiple(
        mail, datetime=FixedNow, make_msgid=lambda idstring=None, domain=None: f"<{MSG_ID}@{domain}>")


def latin(raw: bytes) -> str:
    return raw.decode("latin-1")


# --- made-up mail -----------------------------------------------------------------------------------------------------

NAMES = ["Aida", "Аида Тестова", "Dr. Ann", "Bob (HR)", '"Lee, Ann"', '"q\\"x"', "Jürgen", "=?utf-8?q?Zo=C3=AB?=",
         "=?windows-1251?B?wOjk4A==?=", "=?koi8-r?q?=E1=C9=C4=C1?=", "O'Neil", "Test Team @ Acme", "a.b", "A <x> B",
         "=?utf-8?q?a=2Cb?=", "=?utf-8?b?0JDQudC00LA=?= =?utf-8?b?INCi?=", "=?bad", "=?x-none?q?abc?=", "Recruiting | X"]
USERS = ["aida", "hr.team", "no-reply", "a+b", '"odd user"', "x..y", ".x", "x.", "Ü", "=?utf-8?q?ab?=", "a b", "(c)a"]
DOMAINS = ["example.com", "Mail.Example.ORG", "[10.0.0.1]", "[bad", "x y", "example.com.", ".com", "a@b", "пример.рф",
           "(c)example.com", "example . com"]
ADDR_BITS = ["<", ">", "@", ",", ";", ":", ".", "(", ")", '"', "\\", "[", "]", " ", "  ", "\t", "a", "bob", "x@example.com",
             "<y@example.com>", "Team:", "=?utf-8?q?h=C3=A9?=", "é", "(note)", "=?", "?=", "@example.com", "\r\n ", "''"]
WORDS = ["Interview", "invitation", "Приглашение", "на", "интервью", "Re:", "=?utf-8?q?Caf=C3=A9_au?=",
         "=?utf-8?B?0J/RgNC40LLQtdGC?=", "=?windows-1251?q?=CF=F0=E8=E2=E5=F2?=", "=?iso-8859-1?q?=E9t=E9?=",
         "=?utf-8?q?broken", "=?utf-8?x?abc?=", "=?utf-8*en?q?lang?=", "=?utf-8?b?YWI?=", "=?utf-8?b?Y?=",
         "=?utf-8?q?a b?=", "=?utf-8?q?a?=x", "x=?utf-8?q?a?=", "=?utf-8?q?=?=41?=", "=?q?", "?=", "ü", "€100", "C++",
         "\u00a0", "a\x1fb", "=?us-ascii?q?=E9?=", "=?utf-8?q?=E9?=", "=?utf-8?q??=", "=?utf-8?q?=0A?=", "=?koi8-r?B?8NLJ18XU?="]
DATES = ["Tue, 01 Dec 2026 10:00:00 +0500", "1 Dec 2026 10:00 +0000", "Tue, 1 Dec 26 10:00:00 GMT", "Dec 1 2026 10:00:00",
         "01-Dec-2026 10:00:00 EST", "Tue, 01 Dec 2026 10:00:00 -0000", "Tue,1 Dec 2026 10:00:00+0300", "",
         "Tue, 01 Dec 2026 10.30.15 MSK", "yesterday", "32 Dec 2026 10:00:00 +0000", "1 Dec 2026 25:00:00 +0000",
         "Tue, 01 Dec 2026 10:00:60 +0000", "1 December, 69 1:2:3 PDT", "10:00:00 1 Dec 2026", "1 Dec 1 10:00:00 +0000",
         "2026-12-01T10:00:00Z", "1 Dec 99999999999 10:00:00 +0000", "1 Dec 2026 10:00:00 +9999", "1 Dec 2026 10:00:00 (UTC)",
         "Tue, 01 Dec 2026 10:00:00 +0530 (IST)", "31 Dec 9999 23:00:00 -0500", "1 Dec +2026 1_0:00:00 0", "1 Dec, 2026 9:5",
         "Tue Dec  1 10:00:00 2026", "1 Dec 2026 10:00:00 +99999999999999999999", "1 дек 2026 10:00:00 +0000"]
IDS = ["<a1@example.com>", "<b2@mail.example.com>", "<x y@example.com>", "no-brackets@example.com", "<>", "<a@[1.2.3.4]>",
       " <c3@example.com> (note)", "<d4>", "<\"q\"@example.com>", "<a..b@example.com>", "<e5@example.com", "<é@example.com>",
       "<a@b@c>", "<=?utf-8?q?x?=@example.com>"]
CHARSETS = ["utf-8", "UTF8", "windows-1251", "cp1251", "koi8-r", "KOI8-U", "iso-8859-1", "iso-8859-5", "ISO_8859-15", "latin1",
            "us-ascii", "cp866", "windows-1252", "utf-16", "utf-16le", "mac-cyrillic", "x-unknown", "", "utf 8", "'utf-8'",
            "unicode-1-1-utf-8", "8859"]
TEXTS = ["Здравствуйте! Приглашаем вас на интервью.", "Hello Ann,\n\nThanks for applying.", "Ünïcödé €5 — ok", "x" * 90,
         "On Mon, 1 Dec 2026 at 10:00, Bob <b@example.com> wrote:", "> quoted", " > quoted too", "-----Original Message-----",
         "From: Bob", "---- Forwarded message ----", "пн, 1 дек. 2026 г. в 10:00, Имя <a@example.com>:", "",
         "вт, 2 декабря 2026 в 9:15, Аня:", "Your security code is 5652 9053.", "Код: X7k29QpA", "code: hello world 12",
         "This code is valid for 24 hours: 12-34-56", "https://example.com/jobs/1?utm=abc#x and http://example.com/a#b",
         "From here on", "= equals =", "trailing  ", "\t", "Best regards,", "--", ".", "a\rb"]
HTMLS = ["<p>Hello</p>", '<a href="https://example.com/j?x=1&amp;y=2">View <b>job</b></a>', "<a href=x>open", "<br>", "<a>none</a>",
         "<style>p{}</style>", "<li>one", "Привет&nbsp;мир", "<a href='a'><a href='b'>nested</a></a>", "&lt;tag&gt;", "<A HREF=C>c</A >",
         "<script>var a='<a href=q>'</script>", "<blockquote>&gt; old</blockquote>", '<a href="">empty</a>', "<a href>bare</a>"]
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
                     f"{name} <@r.example,@s.example:{addr}>", f"{name} {addr}", f"{name} <{addr}", f"Team: {addr}, <b@example.com>;",
                     f"{name}: ;", f"{name} <>"])


def addresses(r: random.Random) -> str:
    if r.random() < 0.3:
        return words(r, ADDR_BITS, 9, "")
    return r.choice([", ", ",", " , ,", ";"]).join(an_address(r) for _ in range(r.choice([1, 1, 1, 2, 3])))


def param(r: random.Random, name: str, value: str) -> str:
    quoted = '"' + value.replace("\\", "\\\\").replace('"', '\\"') + '"'
    pct = "".join(chr(b) if chr(b).isalnum() and b < 128 else f"%{b:02X}" for b in value.encode())
    half = len(pct) // 2 if "%" not in pct else pct.find("%")
    return r.choice([
        f"; {name}={quoted}", f"; {name}={quoted}", f"; {name}={quoted}", f"; {name}={value}", f";{name.upper()} = {quoted}",
        f"; {name}*=utf-8''{pct}", f"; {name}*0={quoted}", f"; {name}*0*=utf-8''{pct[:half]};\r\n {name}*1*={pct[half:]}",
        f"; {name}*=\"utf-8''{pct}\"", f"; {name}", f"; {name}=", f"; {name}=\"{value}", f"; {name}*0=a; {name}*1=b", f"; {name}*={value}",
        f"; {name}*x={value}", f"; x=1; {name}={quoted} junk", f"; {name}*1=b; {name}*0=a", f";; {name}={quoted};", f"; {name}*='en'{pct}",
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
        text, ctype = "BEGIN:VCALENDAR\r\nSUMMARY:Интервью\r\nEND:VCALENDAR", r.choice(["text/calendar", "Text/Calendar", "application/ics"])
    elif kind == "pdf":
        text, ctype = "%PDF", "application/pdf"
    elif kind == "odd":
        text, ctype = words(r, TEXTS, 3, "\n"), r.choice(["text", "text/", "/plain", "text/plain/x", "text / plain", "", "message/rfc822",
                                                         "message/delivery-status", "TEXT/PLAIN", "text/enriched", "multipart/mixed", "é/x"])
    else:
        text, ctype = words(r, TEXTS, 8, "\n"), "text/plain"
    try:
        raw = text.encode(charset or "utf-8", "replace")
    except LookupError:
        raw = text.encode(r.choice(["utf-8", "cp1251"]), "replace")
    cte = r.choice(["base64", "base64", "quoted-printable", "quoted-printable", "8bit", "7bit", "", "BASE64 ", "Quoted-Printable (x)", "é", "binary"])
    if "base64" in cte.lower():
        raw = base64.encodebytes(raw)
        if r.random() < 0.3:
            raw = r.choice([raw.rstrip(b"=\n"), b"!" + raw, raw[:-3], raw.replace(b"\n", b" \r\n"), raw + b"tail", b"@@@"])
    elif "quoted" in cte.lower():
        raw = b"".join(bytes([b]) if 32 < b < 127 and b != 61 or b in b" \n" else b"=%02X" % b for b in raw)
        if r.random() < 0.3:
            raw = r.choice([raw.replace(b"=", b"=\r\n=", 2), raw + b"=", raw + b"=4", raw.lower(), raw + b"= \nx", raw + b"=zz=="])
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
        head.append(f"Content-Disposition: {with_params(r, value, {'filename': r.choice(FILES)} if r.random() < 0.7 else {})}")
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
    head = f"Content-Type: {with_params(r, ctype, params) if r.random() < 0.25 else ctype + ''.join(f'; {k}=' + chr(34) + v + chr(34) for k, v in params.items())}\n"
    if r.random() < 0.05:
        head = f"Content-Type: {ctype}\n"
    out = head.encode() + b"\n" + r.choice([b"", b"", b"preamble\n", b"\n"])
    for _ in range(r.randint(0 if r.random() < 0.1 else 1, 3)):
        out += f"--{b}{r.choice(['', '', '', ' ', '  x'])}\n".encode() + a_body(r, depth + 1) + r.choice([b"\n", b"\n", b"\n\n", b""])
    return out + r.choice([f"--{b}--\n", f"--{b}--\n", f"--{b}--", "", f"--{b}\n", f"--{b}-- \nepilogue\n"]).encode()


def a_message(r: random.Random, depth: int = 0) -> bytes:
    head: list[str] = []

    def add(name: str, value: str, odds: float) -> None:
        if r.random() < odds:
            head.append(f"{r.choice([name, name, name.lower(), name.upper()])}{r.choice([': ', ': ', ':', ':  '])}{value}\n")

    add("From", addresses(r) if r.random() < 0.5 else coded(r, an_address(r)), 0.95)
    add("To", addresses(r), 0.8)
    add("Cc", addresses(r), 0.3)
    add("To", addresses(r), 0.05)
    add("Subject", coded(r, words(r, WORDS, 6)) if r.random() < 0.5 else words(r, WORDS, 6, r.choice([" ", "", "  ", "\n "])), 0.95)
    add("Date", r.choice(DATES), 0.9)
    add("Message-ID", r.choice(IDS), 0.85)
    add("In-Reply-To", words(r, IDS, 2), 0.4)
    add("References", words(r, IDS, 4, r.choice([" ", "\r\n ", ""])), 0.4)
    add("Auto-Submitted", r.choice(["no", "auto-replied", "No", "", "auto-generated (x)"]), 0.15)
    add("Precedence", r.choice(["bulk", "list", "first-class", "Junk", "bulk "]), 0.15)
    add("List-Id", r.choice(["<list.example.com>", ""]), 0.1)
    r.shuffle(head)
    if r.random() < 0.08:
        head.insert(r.randint(0, len(head)), r.choice(["not a header\n", "From x Mon\n", ": no name\n", " continued\n", "X Y: 1\n", "Bad\x01: 1\n", "\n"]))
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
        for text in (rows, b"\xef\xbb\xbfab", b"\xff\xfea\0b\0", b"\xfe\xff\0a", b"\xd8\x3d\xde\x00\x00", b"a\xd8\0a\0\xdc", b"\xf0\x9f\x98", b"\xed\xa0\x80"):
            out.append(f"Content-Type: text/plain; charset={n}\n\n".encode() + text)
    return out


# --- the answers ------------------------------------------------------------------------------------------------------

def parsed(raw: bytes) -> dict | None:
    try:
        m = mail.parse_email(raw, body_chars=400)
    except Exception:
        return None
    out = {k: getattr(m, k) for k in ("ext_id", "ts", "from_addr", "from_name", "to", "subject", "text", "links",
                                      "in_reply_to", "references", "invites", "auto")}
    out["ext_id"] = re.sub(r"^<no-id-.*", "<no-id>", out["ext_id"])
    return {k: v for k, v in out.items() if v}


def mail_cases(r: random.Random, n: int) -> list[dict]:
    raws = [a_message(r) for _ in range(n)] + charset_mail()
    return [{"raw": latin(raw), "want": parsed(raw)} for raw in raws]


def build(cases: int = 250) -> dict:
    r = random.Random(SEED)
    with fixed():
        return {"mail": mail_cases(r, cases)}


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    ap.add_argument("--cases", type=int, default=250)
    ap.add_argument("--out", type=Path, default=OUT)
    args = ap.parse_args(argv)
    args.out.write_text(dump(build(args.cases)), encoding="utf-8", newline="\n")
    print(f"wrote {args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
