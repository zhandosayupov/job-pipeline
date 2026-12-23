//! The IMAP and SMTP clients against scripted servers in memory: what goes over the wire, and what is made of the
//! answers. The IMAP cases are those of `test_inbox_mail.py`.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::rc::Rc;

use jiff::civil::{Date, date};
use jobpipe_mail::imap::{Cursor, GmailImap, Mailbox};
use jobpipe_mail::smtp::{Outbox, Outgoing, SendError, Smtp};

/// A connection whose other end is a function from a line (without its end) to an answer.
struct Wire<S> {
    server: Rc<RefCell<S>>,
    sent: Vec<u8>,
    answers: Vec<u8>,
}

trait Server {
    fn greeting(&self) -> Vec<u8>;
    /// Takes what it understands from the front of `input`. None hangs up.
    fn serve(&mut self, input: &mut Vec<u8>) -> Option<Vec<u8>>;
}

impl<S: Server> Wire<S> {
    fn new(server: &Rc<RefCell<S>>) -> Self {
        Self {
            server: server.clone(),
            sent: Vec::new(),
            answers: server.borrow().greeting(),
        }
    }
}

impl<S> Read for Wire<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(self.answers.len()).min(7); // in small pieces, as networks do
        buf[..n].copy_from_slice(&self.answers[..n]);
        self.answers.drain(..n);
        Ok(n)
    }
}

impl<S: Server> Write for Wire<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.sent.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.server.borrow_mut().serve(&mut self.sent) {
            Some(answer) => self.answers.extend(answer),
            None => self.sent.clear(),
        }
        Ok(())
    }
}

fn take_line(input: &mut Vec<u8>) -> Option<String> {
    let end = input.windows(2).position(|w| w == b"\r\n")?;
    let line = String::from_utf8(input.drain(..end).collect()).unwrap();
    input.drain(..2);
    Some(line)
}

// --- IMAP

/// Just enough of Gmail: messages by UID, flags never touched.
struct Imap {
    messages: BTreeMap<u64, Vec<u8>>,
    validity: u64,
    login: &'static str,
    calls: Vec<String>,
    /// The command that waits for a literal of this size.
    waiting: Option<(String, usize)>,
    literals: Vec<Vec<u8>>,
    hang_up_at: &'static str,
}

fn imap(messages: &[(u64, &str)]) -> Rc<RefCell<Imap>> {
    Rc::new(RefCell::new(Imap {
        messages: messages
            .iter()
            .map(|(u, m)| (*u, m.as_bytes().to_vec()))
            .collect(),
        validity: 11,
        login: "OK signed in",
        calls: Vec::new(),
        waiting: None,
        literals: Vec::new(),
        hang_up_at: "nothing",
    }))
}

impl Imap {
    fn answer(&mut self, line: &str) -> Vec<u8> {
        let (tag, command) = line.split_once(' ').unwrap();
        self.calls.push(command.to_owned());
        let mut out = Vec::new();
        let words: Vec<&str> = command.split(' ').collect();
        let mut done = "OK done".to_owned();
        match words[..] {
            ["LOGIN", ..] => done = self.login.into(),
            ["LOGOUT"] => out.extend(b"* BYE see you\r\n"),
            ["LIST", ..] => out.extend(
                b"* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (\\Sent) \"/\" \"[Gmail]/Sent Mail\"\r\n\
                  * LIST (\\Drafts) \"/\" \"[Gmail]/Drafts\"\r\n",
            ),
            ["EXAMINE", ..] => {
                let n = self.messages.len();
                out.extend(format!("* {n} EXISTS\r\n* OK [UIDVALIDITY {}] valid\r\n", self.validity).into_bytes());
            }
            ["UID", "SEARCH", ref what @ ..] => {
                let all = self.messages.keys().copied();
                let uids: Vec<u64> = match what {
                    ["UID", range] => {
                        let from: u64 = range.split_once(':').unwrap().0.parse().unwrap();
                        let newer: Vec<u64> = all.clone().filter(|u| *u >= from).collect();
                        if newer.is_empty() { all.max().into_iter().collect() } else { newer }
                    }
                    ["ALL"] => all.collect(),
                    _ => all.filter(|u| *u >= 2).collect(), // number 1 is older than the window
                };
                let uids: Vec<String> = uids.iter().map(u64::to_string).collect();
                out.extend(format!("* SEARCH {}\r\n", uids.join(" ")).trim_end().as_bytes());
                out.extend(b"\r\n");
            }
            ["UID", "FETCH", uids, ref what @ ..] => {
                assert!(what.join(" ").contains("BODY.PEEK[]"), "never marks mail as read");
                for uid in uids.split(',').map(|u| u.parse::<u64>().unwrap()) {
                    let m = &self.messages[&uid];
                    let head = format!("* {uid} FETCH (UID {uid} X-GM-THRID 99{uid} BODY[] {{{}}}\r\n", m.len());
                    out.extend(head.into_bytes());
                    out.extend(m);
                    out.extend(b")\r\n");
                }
                out.extend(b"* 7 FETCH (FLAGS (\\Seen))\r\n"); // somebody reads mail elsewhere
            }
            ["APPEND", ..] => {}
            _ => done = "BAD what?".into(),
        }
        out.extend(format!("{tag} {done}\r\n").into_bytes());
        out
    }
}

impl Server for Imap {
    fn greeting(&self) -> Vec<u8> {
        b"* OK Gimap ready\r\n".to_vec()
    }

    fn serve(&mut self, input: &mut Vec<u8>) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            if let Some((line, size)) = self.waiting.take() {
                if input.len() < size + 2 {
                    self.waiting = Some((line, size));
                    return Some(out);
                }
                self.literals.push(input.drain(..size).collect());
                input.drain(..2);
                out.extend(self.answer(&line));
                continue;
            }
            let Some(line) = take_line(input) else {
                return Some(out);
            };
            if line.contains(self.hang_up_at) {
                return None;
            }
            match line.strip_suffix('}').and_then(|l| l.rsplit_once(" {")) {
                Some((command, size)) => {
                    self.waiting = Some((command.to_owned(), size.parse().unwrap()));
                    out.extend(b"+ go on\r\n");
                }
                None => out.extend(self.answer(&line)),
            }
        }
    }
}

fn since() -> Date {
    date(2026, 11, 26)
}

fn open(server: &Rc<RefCell<Imap>>) -> GmailImap<Wire<Imap>> {
    GmailImap::login(Wire::new(server), "u@example.com", "pw").unwrap()
}

#[test]
fn first_the_window_then_the_cursor_then_the_window_again() {
    let server = imap(&[(1, "a"), (2, "b"), (3, "c\r\nJ5 OK not an answer\r\n")]);
    let mut mb = open(&server);
    let mut fetch = |cursor, limit| {
        let (got, cursor) = mb.fetch_new("inbox", cursor, since(), limit).unwrap();
        let got: Vec<(String, String)> = got
            .into_iter()
            .map(|f| (String::from_utf8(f.raw).unwrap(), f.thread.unwrap()))
            .collect();
        (got, cursor.unwrap())
    };
    let is = |uidvalidity, last_uid| Cursor {
        uidvalidity,
        last_uid,
    };
    let (got, first) = fetch(None, 10);
    let texts: Vec<&str> = got.iter().map(|g| g.0.as_str()).collect();
    assert_eq!(texts, ["b", "c\r\nJ5 OK not an answer\r\n"]);
    assert!(got[0].1 == "992" && first == is(11, 3));
    assert!(
        server.borrow().calls.contains(&"EXAMINE \"INBOX\"".into()),
        "read-only"
    );

    assert_eq!(fetch(Some(first), 10), (vec![], first)); // "UID 4:*" gives number 3 again
    server.borrow_mut().messages.insert(4, b"d".to_vec());
    let (got, second) = fetch(Some(first), 10);
    assert!(got[0].0 == "d" && second == is(11, 4));

    server.borrow_mut().validity = 12; // the mailbox was rebuilt
    let (got, third) = fetch(Some(second), 2);
    assert!(got.len() == 2 && got[0].0 == "b" && third == is(12, 3));
}

#[test]
fn an_empty_window_starts_at_the_newest_message() {
    let server = imap(&[(1, "a")]);
    let (got, cursor) = open(&server).fetch_new("inbox", None, since(), 10).unwrap();
    assert!(got.is_empty() && cursor.unwrap().last_uid == 1);
    assert_eq!(server.borrow().calls.last().unwrap(), "LOGOUT");
}

#[test]
fn a_folder_that_is_not_there_keeps_its_cursor() {
    let mut mb = open(&imap(&[]));
    assert_eq!(mb.fetch_new("all", None, since(), 10).unwrap(), (vec![], None));
}

#[test]
fn a_draft_goes_to_the_drafts_folder() {
    let server = imap(&[]);
    open(&server).append_draft(b"Subject: Re: x\n\r\nhi\r").unwrap();
    let server = server.borrow();
    assert_eq!(server.literals, [b"Subject: Re: x\r\n\r\nhi\r\n"]);
    assert!(
        server
            .calls
            .iter()
            .any(|c| c.starts_with(r#"APPEND "[Gmail]/Drafts" (\Draft) ""#))
    );
}

#[test]
fn a_refused_sign_in_does_not_show_the_password() {
    let server = imap(&[]);
    server.borrow_mut().login = "NO [AUTHENTICATIONFAILED] not secret-app-pw";
    let e = GmailImap::login(Wire::new(&server), "u@example.com", "secret-app-pw")
        .err()
        .unwrap();
    assert_eq!(e.to_string(), "login failed: b'[AUTHENTICATIONFAILED] not ***'");
    // a password that would end the command is not sent at all
    let e = GmailImap::login(Wire::new(&server), "u@example.com", "x\r\nJ1 DELETE")
        .err()
        .unwrap();
    assert!(e.to_string().starts_with("login failed") && !e.to_string().contains("DELETE"));
}

#[test]
fn a_search_for_each_phrase_the_newest_first() {
    let server = imap(&[(1, "old"), (2, "new"), (3, "newest")]);
    let mut mb = open(&server);
    let found = mb.recent_by_subject(&["b", "код", "b"], since(), 10).unwrap();
    assert_eq!(found, [b"newest".to_vec(), b"new".to_vec()]); // not number 1
    drop(mb);
    let server = server.borrow();
    let searches: Vec<&String> = server.calls.iter().filter(|c| c.contains("SEARCH")).collect();
    let want = [
        "UID SEARCH SINCE 26-Nov-2026 SUBJECT \"b\"",
        "UID SEARCH CHARSET UTF-8 SINCE 26-Nov-2026 SUBJECT",
    ];
    assert_eq!(searches, want);
    assert_eq!(server.literals, ["код".as_bytes()]);
    assert!(
        server
            .calls
            .iter()
            .all(|c| !c.contains("STORE") && !c.contains("SELECT")),
        "read-only"
    );
}

#[test]
fn a_lost_connection_is_an_error_and_not_an_empty_mailbox() {
    let server = imap(&[(2, "b")]);
    server.borrow_mut().hang_up_at = "FETCH";
    let mut mb = open(&server);
    assert!(mb.fetch_new("inbox", None, since(), 10).is_err());
    assert!(mb.recent_by_subject(&["b"], since(), 10).is_err());
}

// --- SMTP

/// Answers the lines that start with one of these; hangs up at an empty answer. "." answers the message.
struct Mta {
    rules: Vec<(&'static str, &'static str)>,
    calls: Vec<String>,
    message: Option<Vec<u8>>,
    in_data: bool,
}

const HELLO: &str =
    "250-mx.example at your service\r\n250-SIZE 35882577\r\n250-8BITMIME\r\n250 AUTH LOGIN PLAIN XOAUTH2";

fn mta(rules: &[(&'static str, &'static str)]) -> Rc<RefCell<Mta>> {
    let usual = [
        ("EHLO", HELLO),
        ("AUTH", "235 2.7.0 Accepted"),
        ("MAIL", "250 ok"),
        ("RCPT", "250 ok"),
        ("DATA", "354 go ahead"),
        (".", "250 2.0.0 OK queued"),
        ("RSET", "250 ok"),
        ("QUIT", "221 bye"),
    ];
    Rc::new(RefCell::new(Mta {
        rules: rules.iter().copied().chain(usual).collect(),
        calls: Vec::new(),
        message: None,
        in_data: false,
    }))
}

impl Server for Mta {
    fn greeting(&self) -> Vec<u8> {
        b"220 mx.example ESMTP\r\n".to_vec()
    }

    fn serve(&mut self, input: &mut Vec<u8>) -> Option<Vec<u8>> {
        let line = if self.in_data {
            let end = input.windows(5).position(|w| w == b"\r\n.\r\n").unwrap();
            self.message = Some(input.drain(..end + 2).collect());
            input.clear();
            self.in_data = false;
            ".".to_owned()
        } else {
            take_line(input)?
        };
        let answer = self
            .rules
            .iter()
            .find(|(start, _)| line.starts_with(start))
            .map_or("500 what?", |r| r.1);
        self.calls.push(line);
        self.in_data = answer.starts_with("354");
        (!answer.is_empty()).then(|| format!("{answer}\r\n").into_bytes())
    }
}

fn letter(to: &[&str]) -> Outgoing {
    Outgoing {
        from: "alex@example.com".into(),
        to: to.iter().map(|t| (*t).to_owned()).collect(),
        raw: b"Subject: x\r\n\r\n.hidden\r\nbye".to_vec(),
    }
}

fn sign_in(server: &Rc<RefCell<Mta>>) -> Result<Smtp<Wire<Mta>>, SendError> {
    Smtp::login(Wire::new(server), "u@example.com", "secret pw")
}

fn send(server: &Rc<RefCell<Mta>>) -> Result<Vec<String>, SendError> {
    sign_in(server).unwrap().send(&letter(&["jobs@example.com"]))
}

#[test]
fn a_message_is_sent_once() {
    let server = mta(&[]);
    assert_eq!(send(&server), Ok(vec![]));
    let server = server.borrow();
    let want = [
        "EHLO [127.0.0.1]",
        "AUTH PLAIN AHVAZXhhbXBsZS5jb20Ac2VjcmV0IHB3",
        "MAIL FROM:<alex@example.com> size=26",
        "RCPT TO:<jobs@example.com>",
        "DATA",
        ".",
        "QUIT",
    ];
    assert_eq!(server.calls, want);
    assert_eq!(
        server.message.as_deref(),
        Some(&b"Subject: x\r\n\r\n..hidden\r\nbye\r\n"[..])
    );
}

#[test]
fn what_a_server_refuses_was_not_sent() {
    for (refusal, says) in [
        ("MAIL", "not sent: sender: 550 no"),
        ("RCPT", "not sent: receiver: 550 no"),
        ("DATA", "not sent: DATA: 550 no"),
        (".", "not sent: message: 550 no"),
    ] {
        let server = mta(&[(refusal, "550 no")]);
        let e = send(&server).unwrap_err();
        assert!(e.to_string() == says && !e.may_have_been_sent(), "{e}");
        assert!(server.borrow().calls.contains(&"RSET".into()));
    }
}

#[test]
fn a_connection_lost_during_the_message_leaves_the_outcome_open() {
    let e = send(&mta(&[(".", "")])).unwrap_err();
    assert!(e.may_have_been_sent(), "{e}");
    for before in ["MAIL", "RCPT", "DATA"] {
        assert!(!send(&mta(&[(before, "")])).unwrap_err().may_have_been_sent());
    }
    // and the connection is not used again
    let server = mta(&[(".", "")]);
    let mut smtp = sign_in(&server).unwrap();
    smtp.send(&letter(&["jobs@example.com"])).unwrap_err();
    let asked = server.borrow().calls.len();
    assert!(
        !smtp
            .send(&letter(&["jobs@example.com"]))
            .unwrap_err()
            .may_have_been_sent()
    );
    drop(smtp);
    assert_eq!(server.borrow().calls.len(), asked);
}

#[test]
fn trouble_with_the_goodbye_does_not_undo_a_sent_message() {
    assert_eq!(send(&mta(&[("QUIT", "")])), Ok(vec![]));
}

#[test]
fn one_of_two_receivers_is_refused() {
    let server = mta(&[("RCPT TO:<b@", "550 nobody")]);
    let refused = sign_in(&server)
        .unwrap()
        .send(&letter(&["a@example.com", "b@example.com"]));
    assert_eq!(refused, Ok(vec!["b@example.com".into()]));
}

#[test]
fn addresses_that_cannot_be_sent_to_are_not_tried() {
    let server = mta(&[]);
    for to in [
        &["мария@example.com"][..],
        &[""],
        &[],
        &["a@example.com>\r\nRCPT TO:<b@example.com"],
    ] {
        assert!(
            !sign_in(&server)
                .unwrap()
                .send(&letter(to))
                .unwrap_err()
                .may_have_been_sent()
        );
    }
    assert!(server.borrow().calls.iter().all(|c| !c.starts_with("MAIL")));
}

#[test]
fn signing_in() {
    // LOGIN when PLAIN is refused
    let server = mta(&[
        ("AUTH PLAIN", "504 not that"),
        ("AUTH LOGIN dUBleGFtcGxlLmNvbQ==", "334 UGFzc3dvcmQ6"),
        ("c2VjcmV0IHB3", "235 fine"),
    ]);
    assert!(sign_in(&server).is_ok());
    // an error never holds the password, not even when the server repeats it
    let echo = "535 no: secret pw c2VjcmV0IHB3 AHVAZXhhbXBsZS5jb20Ac2VjcmV0IHB3";
    let e = sign_in(&mta(&[("AUTH", echo)])).err().unwrap();
    assert_eq!(e.to_string(), "not sent: sign-in: 535 no: *** *** ***");
    let e = sign_in(&mta(&[("EHLO", "250 no extensions")])).err().unwrap();
    assert!(!e.may_have_been_sent());
}
