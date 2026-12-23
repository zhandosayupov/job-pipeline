"""Sending an application e-mail through Gmail SMTP with the app password of ADR 0010 (ADR 0047)."""
from __future__ import annotations

import contextlib
import smtplib
import ssl
from email.message import EmailMessage
from email.utils import formatdate, make_msgid


def build_application(*, from_name: str, from_addr: str, to_addr: str, subject: str, body: str,
                      pdf: bytes, pdf_name: str) -> EmailMessage:
    m = EmailMessage()
    m["From"] = f"{from_name} <{from_addr}>" if from_name else from_addr
    m["To"] = to_addr
    m["Subject"] = " ".join(subject.split())
    m["Date"] = formatdate(localtime=False)
    m["Message-ID"] = make_msgid(domain=from_addr.rpartition("@")[2] or "jobpipe.local")
    m.set_content(body)
    m.add_attachment(pdf, maintype="application", subtype="pdf", filename=pdf_name)
    return m


class _Gmail(smtplib.SMTP_SSL):
    def __exit__(self, *exc) -> None:
        """The goodbye says nothing about the message: an odd answer to QUIT must not look like a failed sending."""
        with contextlib.suppress(Exception):
            super().__exit__(*exc)
        self.close()


def gmail_smtp(user: str, password: str, host: str = "smtp.gmail.com") -> smtplib.SMTP_SSL:
    """A signed-in connection (a context manager)."""
    # The context is given on purpose: smtplib alone checks no certificate.
    conn = _Gmail(host, 465, timeout=60, context=ssl.create_default_context())
    try:
        conn.login(user, password)
    except Exception:
        conn.close()
        raise
    return conn
