//! Sending an application e-mail through Gmail SMTP with the app password of ADR 0010 (`adapters/inbox/smtp.py`,
//! ADR 0047).

use std::io::{BufReader, Read, Write};

use jobpipe_core::pystr::squeeze;

use crate::header;
use crate::mail::{BadMail, Stamp, base64_lines, encode_text, header_line, message_id, sender};
use crate::mime::encode_base64;
use crate::net::{self, TlsStream, without_secrets};
use crate::rfc822;

pub const GMAIL_HOST: &str = "smtp.gmail.com";
const PORT: u16 = 465;

pub struct Application<'a> {
    pub from_name: &'a str,
    pub from_addr: &'a str,
    pub to_addr: &'a str,
    pub subject: &'a str,
    pub body: &'a str,
    pub pdf: &'a [u8],
    pub pdf_name: &'a str,
}

/// A message ready to send.
#[derive(Debug, Clone, PartialEq)]
pub struct Outgoing {
    pub from: String,
    pub to: Vec<String>,
    /// Headers and body with CRLF line ends.
    pub raw: Vec<u8>,
}

/// The bytes are those of `smtplib.send_message(EmailMessage)`.
pub fn build_application(a: &Application, stamp: &Stamp) -> Result<Outgoing, BadMail> {
    let from = sender(a.from_name, a.from_addr);
    let mut out = header_line("From", &from)?;
    out += &header_line("To", a.to_addr)?;
    out += &header_line("Subject", &squeeze(a.subject))?;
    out += &header_line("Date", &rfc822::format_date(rfc822::utc(stamp.now), "-0000"))?;
    out += &header_line("Message-ID", &message_id(stamp, a.from_addr))?;
    out += "MIME-Version: 1.0\r\n";
    out += &header_line(
        "Content-Type",
        &format!("multipart/mixed; boundary=\"{}\"", stamp.boundary),
    )?;

    let (encoding, body) = encode_text(a.body);
    out += &format!("\r\n--{}\r\n", stamp.boundary);
    out += &header_line("Content-Type", "text/plain; charset=\"utf-8\"")?;
    out += &header_line("Content-Transfer-Encoding", encoding)?;
    out += "\r\n";
    for line in body.split_inclusive('\n') {
        if line.starts_with("From ") {
            out.push('>'); // looks like the start of a message in a mailbox file
        }
        out += line.trim_end_matches('\n');
        out += "\r\n";
    }

    out += &format!("\r\n--{}\r\n", stamp.boundary);
    out += &header_line("Content-Type", "application/pdf")?;
    out += &header_line("Content-Transfer-Encoding", "base64")?;
    let name = match a.pdf_name {
        "" => "; filename".into(),
        n if n.is_ascii() => format!("; filename={}", header::quote_string(n)),
        n => format!("; filename*=utf-8''{}", header::percent_encode(n)),
    };
    out += &header_line("Content-Disposition", &format!("attachment{name}"))?;
    out += "MIME-Version: 1.0\r\n\r\n";
    out += &base64_lines(a.pdf).replace('\n', "\r\n");
    out += &format!("\r\n--{}--\r\n", stamp.boundary);

    // whom the headers name, so the two cannot differ
    let shown = |value: &str| Ok::<_, BadMail>(vec![header::address_text(&header::address_list(value)?)?]);
    let addresses =
        |value: &str| Ok::<_, BadMail>(rfc822::addresses(&shown(value)?).into_iter().map(|(_, a)| a));
    Ok(Outgoing {
        from: addresses(&from)?.next().unwrap_or_default(),
        to: addresses(a.to_addr)?.collect(),
        raw: out.into_bytes(),
    })
}

/// What became of a message that was not sent for certain.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum SendError {
    /// The server never took it.
    #[error("not sent: {0}")]
    NotSent(String),
    /// The connection broke while the message was handed over: it may or may not be on its way. Never send it again
    /// without the owner's word.
    #[error("it is not known whether this was sent: {0}")]
    Unknown(String),
}

impl SendError {
    pub fn may_have_been_sent(&self) -> bool {
        matches!(self, Self::Unknown(_))
    }
}

pub trait Outbox {
    /// Hands one message over. Gives the receivers the server refused, when it took the message for others.
    fn send(&mut self, mail: &Outgoing) -> Result<Vec<String>, SendError>;
}

/// A signed-in connection. Says goodbye when it is dropped.
pub struct Smtp<S: Read + Write> {
    stream: BufReader<S>,
    /// The connection is of no use any more.
    broken: bool,
    /// The largest message the server says it takes, when it says so.
    takes_size: bool,
}

struct Answer {
    code: u16,
    text: String,
}

type Fail = String;

pub fn gmail_smtp(user: &str, password: &str) -> Result<Smtp<TlsStream>, SendError> {
    let stream = net::connect(GMAIL_HOST, PORT).map_err(|e| SendError::NotSent(e.to_string()))?;
    Smtp::login(stream, user, password)
}

impl<S: Read + Write> Smtp<S> {
    /// Greets the server on a fresh connection and signs in.
    pub fn login(stream: S, user: &str, password: &str) -> Result<Self, SendError> {
        let mut smtp = Self {
            stream: BufReader::new(stream),
            broken: false,
            takes_size: false,
        };
        let plain = encode_base64(format!("\0{user}\0{password}").as_bytes());
        let coded = encode_base64(password.as_bytes());
        smtp.sign_in(user, &plain, &coded)
            .map_err(|e| SendError::NotSent(without_secrets(&e, &[&plain, &coded, password])))?;
        Ok(smtp)
    }

    fn sign_in(&mut self, user: &str, plain: &str, password: &str) -> Result<(), Fail> {
        self.answer()?.expect("greeting", &[220])?;
        // no host name of its own: this one says so and is valid
        let hello = self.command("EHLO [127.0.0.1]")?.expect("EHLO", &[250])?;
        let words = |name: &str| {
            hello.lines().skip(1).find_map(|l| {
                let mut w = l.split([' ', '=']).map(str::to_uppercase);
                (w.next()? == name).then(|| w.collect::<Vec<_>>())
            })
        };
        self.takes_size = words("SIZE").is_some();
        let ways = words("AUTH").ok_or("the server does not let anyone sign in")?;
        let mut failed = String::from("no way to sign in that both sides know");
        if ways.iter().any(|w| w == "PLAIN") {
            match self
                .command(&format!("AUTH PLAIN {plain}"))?
                .expect("sign-in", &[235, 503])
            {
                Ok(_) => return Ok(()),
                Err(e) => failed = e,
            }
        }
        if ways.iter().any(|w| w == "LOGIN") {
            let mut answer = self.command(&format!("AUTH LOGIN {}", encode_base64(user.as_bytes())))?;
            if answer.code == 334 {
                answer = self.command(password)?;
            }
            match answer.expect("sign-in", &[235, 503]) {
                Ok(_) => return Ok(()),
                Err(e) => failed = e,
            }
        }
        Err(failed)
    }

    fn broke(&mut self, e: std::io::Error) -> Fail {
        self.broken = true;
        e.to_string()
    }

    fn command(&mut self, line: &str) -> Result<Answer, Fail> {
        if line.contains(['\r', '\n']) {
            return Err("a line break inside a command".into());
        }
        net::send(&mut self.stream, &[line.as_bytes(), b"\r\n"]).map_err(|e| self.broke(e))?;
        self.answer()
    }

    fn answer(&mut self) -> Result<Answer, Fail> {
        let mut text = Vec::new();
        loop {
            let line = net::read_line(&mut self.stream).map_err(|e| self.broke(e))?;
            let line = String::from_utf8_lossy(&line).into_owned();
            let code = line.get(..3).and_then(|c| c.parse().ok());
            text.push(line.get(4..).unwrap_or("").trim().to_owned());
            match code {
                Some(code) if line.as_bytes().get(3) != Some(&b'-') => {
                    // 421: the server hangs up
                    self.broken |= code == 421;
                    let text = text.join("\n");
                    return Ok(Answer { code, text });
                }
                Some(_) if text.len() < 1000 => {}
                _ => {
                    self.broken = true;
                    return Err("the server does not speak SMTP".into());
                }
            }
        }
    }

    /// Up to the point where the server has the whole message. The receivers it refused.
    fn hand_over(&mut self, mail: &Outgoing) -> Result<Vec<String>, SendError> {
        let not_sent = SendError::NotSent;
        let bad = |a: &String| a.is_empty() || !a.is_ascii() || a.contains(['<', '>', ' ', '\r', '\n']);
        if mail.to.is_empty() || bad(&mail.from) || mail.to.iter().any(bad) {
            return Err(not_sent("not an address this can send to or from".into()));
        }
        let size = if self.takes_size {
            format!(" size={}", mail.raw.len())
        } else {
            String::new()
        };
        let from = self
            .command(&format!("MAIL FROM:<{}>{size}", mail.from))
            .map_err(not_sent)?;
        from.expect("sender", &[250]).map_err(not_sent)?;
        let (mut refused, mut why) = (Vec::new(), String::new());
        for to in &mail.to {
            let answer = self.command(&format!("RCPT TO:<{to}>")).map_err(not_sent)?;
            if let Err(e) = answer.expect("receiver", &[250, 251]) {
                refused.push(to.clone());
                why = e;
            }
        }
        if refused.len() == mail.to.len() || self.broken {
            return Err(not_sent(why));
        }
        self.command("DATA")
            .map_err(not_sent)?
            .expect("DATA", &[354])
            .map_err(not_sent)?;
        let mut body = Vec::with_capacity(mail.raw.len() + 64);
        for line in mail.raw.split_inclusive(|b| *b == b'\n') {
            if line.starts_with(b".") {
                body.push(b'.');
            }
            body.extend_from_slice(line);
        }
        if !body.ends_with(b"\r\n") {
            body.extend_from_slice(b"\r\n");
        }
        // from here on a broken connection leaves the outcome open
        let sent = net::send(&mut self.stream, &[&body, b".\r\n"]).map_err(|e| self.broke(e));
        let answer = sent.and_then(|()| self.answer()).map_err(SendError::Unknown)?;
        answer.expect("message", &[250]).map_err(not_sent)?;
        Ok(refused)
    }
}

impl Answer {
    fn expect(self, what: &str, codes: &[u16]) -> Result<String, Fail> {
        if codes.contains(&self.code) {
            return Ok(self.text);
        }
        let text: String = squeeze(&self.text).chars().take(200).collect();
        Err(format!("{what}: {} {text}", self.code))
    }
}

impl<S: Read + Write> Outbox for Smtp<S> {
    fn send(&mut self, mail: &Outgoing) -> Result<Vec<String>, SendError> {
        if self.broken {
            return Err(SendError::NotSent("the connection is closed".into()));
        }
        let done = self.hand_over(mail);
        if done.is_err() && !self.broken {
            let _ = self.command("RSET"); // ready for the next message
        }
        done
    }
}

impl<S: Read + Write> Drop for Smtp<S> {
    /// Unlike in Python, trouble with the goodbye does not turn a sent message into a failed one.
    fn drop(&mut self) {
        if !self.broken {
            let _ = self.command("QUIT");
        }
    }
}
