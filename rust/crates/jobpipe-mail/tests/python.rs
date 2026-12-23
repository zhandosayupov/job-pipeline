//! The Python tests of the mail code: `test_inbox_mail.py`, and the parts of `test_s7.py`, `test_triage_reply.py`,
//! `test_email_apply.py` and `test_apply.py` that need no application or queue.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::collections::HashMap;
use std::time::Duration;

use jiff::Timestamp;
use jobpipe_core::clock::{FakeClock, local};
use jobpipe_core::config::{Secrets, example};
use jobpipe_core::db::testing::memory_db;
use jobpipe_core::http::FakeTransport;
use jobpipe_mail::calendar::{
    self, BusyCalendar, SlotRules, booking_links, format_slots, free_slots, parse_ics,
};
use jobpipe_mail::imap::parse_list;
use jobpipe_mail::mail::{
    BODY_CHARS, Reply, Stamp, build_reply, links_of, parse_email, security_code, strip_quoted,
};
use jobpipe_mail::message::InMessage;
use jobpipe_mail::smtp::{Application, build_application};
use jobpipe_mail::triage::{self, Senders, TriageOut, by_rules, check_llm, fallback};
use jobpipe_services::llm::Router;
use serde_json::json;

fn at(t: &str) -> Timestamp {
    t.parse().unwrap()
}

fn read(raw: &[u8]) -> InMessage {
    parse_email(raw, None, BODY_CHARS, at("2026-11-26T06:00:00Z")).unwrap()
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/../../../tests/fixtures/mail/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

fn mail(name: &str) -> InMessage {
    read(&fixture(name))
}

fn list(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

fn stamp() -> Stamp {
    Stamp::new(at("2026-12-07T05:30:00Z"))
}

// --- mail

#[test]
fn a_multipart_mail_gives_the_plain_text_the_links_and_the_threading() {
    let m = parse_email(&fixture("screening.eml"), Some("777"), BODY_CHARS, Timestamp::MIN).unwrap();
    assert_eq!(
        (m.from_addr.as_str(), m.from_name.as_str()),
        ("jane@acme.example", "Jane Recruiter")
    );
    assert_eq!(
        (m.ext_id.as_str(), m.thread_key.as_deref()),
        ("<scr-1@acme.example>", Some("777"))
    );
    assert!(m.text.contains("What is your notice period?"));
    assert!(
        !m.text.contains("I applied yesterday") && !m.text.contains("wrote:"),
        "quoted history is gone"
    );
    assert!(
        m.links
            .contains(&("https://acme.example/careers".into(), "Acme careers".into()))
    );
    assert!(m.ts == "2026-11-25T10:00:00Z" && !m.auto);
}

#[test]
fn encoded_headers_and_mail_sent_by_a_machine() {
    let invite = mail("invite_ru.eml");
    assert!(invite.from_name == "Мария" && invite.subject.contains("Gamma"));
    let alert = mail("hh_alert.eml");
    assert!(alert.auto, "List-Id: a machine sent it");
    assert!(alert.links.iter().any(|(h, _)| h.contains("/vacancy/100000001")));
    let reply = mail("owner_reply.eml");
    assert_eq!(reply.in_reply_to.as_deref(), Some("<scr-1@acme.example>"));
    assert_eq!(reply.references, ["<scr-1@acme.example>"]);
}

#[test]
fn a_mail_without_an_id_or_a_date_gets_the_same_ones_every_time() {
    let raw = b"From: Ann <ann@example.com>\n\nHello";
    let m = read(raw);
    assert!(m.ext_id.starts_with("<no-id-") && m.ext_id == read(raw).ext_id);
    assert_eq!(m.ts, "2026-11-26T06:00:00Z");
}

#[test]
fn the_quoted_history_is_dropped() {
    for (text, kept, gone) in [
        (
            "Sure, Tuesday works.\n\nOn Mon, 1 Dec 2026 at 10:00, Jane <j@a.example> wrote:\n> When?",
            "Tuesday",
            "When",
        ),
        (
            "Подойдёт вторник.\n\nпн, 1 дек. 2026 г. в 10:00, Мария <m@g.example>:\n> Когда?",
            "вторник",
            "Когда",
        ),
        (
            "Thanks!\n-----Original Message-----\nFrom: X\nold text",
            "Thanks",
            "old text",
        ),
    ] {
        let out = strip_quoted(text);
        assert!(out.contains(kept) && !out.contains(gone), "{out}");
    }
}

#[test]
fn broken_html_still_gives_links() {
    let html = r#"<a href="https://x.example/1">One</a><a href="/2">Two"#;
    assert_eq!(links_of(html), [("https://x.example/1".into(), "One".into())]);
}

#[test]
fn a_reply_is_threaded() {
    let reply = Reply {
        from_name: "Alex Example",
        from_addr: "alex@example.com",
        to_addr: "jane@acme.example",
        subject: "C++ Engineer at Acme",
        body: "Hello Jane,\n\nThanks.",
        in_reply_to: Some("<scr-1@acme.example>"),
        references: &list(&["<root@acme.example>"]),
    };
    let m = read(&build_reply(&reply, &stamp()).unwrap());
    assert_eq!(
        (m.subject.as_str(), m.to),
        ("Re: C++ Engineer at Acme", list(&["jane@acme.example"]))
    );
    assert_eq!(m.in_reply_to.as_deref(), Some("<scr-1@acme.example>"));
    assert_eq!(m.references, ["<root@acme.example>", "<scr-1@acme.example>"]);
    assert!(m.text.contains("Thanks.") && m.ts == "2026-12-07T05:30:00Z");
    let again = Reply {
        subject: "RE: x",
        in_reply_to: None,
        references: &[],
        ..reply
    };
    let again = String::from_utf8(build_reply(&again, &stamp()).unwrap()).unwrap();
    assert!(again.contains("Subject: RE: x") && !again.contains("In-Reply-To"));
}

#[test]
fn a_header_cannot_be_smuggled_in() {
    let reply = Reply {
        from_name: "Alex Example",
        from_addr: "alex@example.com",
        to_addr: "jane@acme.example\r\nBcc: eve@example.com",
        subject: "x",
        body: "y",
        in_reply_to: None,
        references: &[],
    };
    assert!(build_reply(&reply, &stamp()).is_err());
    let subject = Reply {
        to_addr: "jane@acme.example",
        subject: "x\nBcc: eve@example.com",
        ..reply
    };
    assert!(build_reply(&subject, &stamp()).is_err());
}

#[test]
fn security_codes() {
    let code = |body: &str| {
        let raw = format!(
            "From: Greenhouse <no-reply@us.greenhouse-mail.io>\nSubject: Security code for your application to Acme\n\
             Date: Tue, 01 Dec 2026 13:32:00 +0000\nContent-Type: text/plain; charset=utf-8\n\n{body}\n"
        );
        let found = security_code(raw.as_bytes(), Timestamp::MIN).unwrap();
        found.map(|(code, subject, ts)| {
            assert!(subject.contains("Acme") && ts == "2026-12-01T13:32:00Z");
            code
        })
    };
    let some = |c: &str| Some(c.to_owned());
    assert_eq!(
        code("Copy and paste this code into the security code field: X7k29QpA"),
        some("X7k29QpA")
    );
    assert_eq!(
        code("Your security code is 5652 9053. It expires in 10 minutes."),
        some("56529053")
    );
    assert_eq!(code("Your security code is 5652-9053."), some("56529053"));
    assert_eq!(code("Код подтверждения: 48 21 07"), some("482107"));
    assert_eq!(code("The code is valid for 24 hours."), None);
    assert_eq!(code("We saved your profile for you."), None);
}

#[test]
fn special_folders_are_found_under_translated_names() {
    let f = parse_list(&[
        r#"(\HasNoChildren) "/" "INBOX""#,
        r#"(\HasChildren \Noselect) "/" "[Gmail]""#,
        r#"(\HasNoChildren \Sent) "/" "[Gmail]/&BB4EQgQ,BEAEMAQyBDsENQQ9BD0ESwQ1-""#,
        r#"(\Drafts \HasNoChildren) "/" "[Gmail]/&BCcENQRABD0EPgQyBDgEOgQ4-""#,
        r#"(\All \HasNoChildren) "/" "[Gmail]/All Mail""#,
    ]);
    assert!(f["inbox"] == "INBOX" && f["sent"].starts_with(r#""[Gmail]/&BB4E"#));
    assert!(f["drafts"].starts_with(r#""[Gmail]/&BCc"#) && f["all"] == r#""[Gmail]/All Mail""#);
}

#[test]
fn an_application_carries_the_cv() {
    let pdf: Vec<u8> = (0..=255).collect();
    let out = build_application(
        &Application {
            from_name: "Alex Example",
            from_addr: "alex@example.com",
            to_addr: "jobs@acme.example",
            subject: "C++ Engineer (Hacker News)",
            body: "Hello,\n\nI would like to join Acme.",
            pdf: &pdf,
            pdf_name: "Alex_Example_CV.pdf",
        },
        &stamp(),
    )
    .unwrap();
    assert_eq!(
        (out.from.as_str(), out.to.clone()),
        ("alex@example.com", list(&["jobs@acme.example"]))
    );
    let text = String::from_utf8(out.raw.clone()).unwrap();
    assert_eq!(text.matches("Content-Type: application/pdf").count(), 1);
    assert!(text.contains("Content-Disposition: attachment; filename=\"Alex_Example_CV.pdf\"\r\n"));
    let m = read(&out.raw);
    assert!(m.to == ["jobs@acme.example"] && m.subject.contains("Hacker News"));
    assert_eq!(m.text, "Hello,\n\nI would like to join Acme.");
}

// --- calendar

const ALMATY: &str = "Asia/Almaty";
const NOW: &str = "2026-11-26T06:00:00Z"; // Thursday 11:00 in Almaty

fn busy() -> Vec<calendar::Event> {
    parse_ics(&String::from_utf8(fixture("busy.ics")).unwrap(), ALMATY).unwrap()
}

#[test]
fn events_in_utc_in_a_zone_all_day_and_cancelled() {
    let events = busy();
    let uids: Vec<&str> = events.iter().map(|e| e.uid.as_str()).collect();
    assert_eq!(uids, ["busy-1", "busy-2", "busy-3"]);
    assert_eq!(events[1].start, at("2026-11-30T05:00:00Z")); // 10:00 in Almaty
    assert_eq!(events[2].start, at("2026-11-30T19:00:00Z")); // local midnight
}

#[test]
fn an_event_without_an_end_date_in_sight_still_counts() {
    let ics = "BEGIN:VEVENT\nDTSTART:20261201T000000Z\nDTEND:99991231T235959Z\nEND:VEVENT";
    assert!(parse_ics(ics, ALMATY).unwrap()[0].end > at("9999-01-01T00:00:00Z"));
}

#[test]
fn slots_skip_busy_days_weekends_and_the_next_hours() {
    let rules = SlotRules::default();
    let slots = free_slots(&busy(), at(NOW), ALMATY, None, &rules).unwrap();
    // Fri 27: busy 09-14, so 14:00; Mon 30 busy all day; Tue 1 a holiday; Wed 2 and Thu 3 at 10:00
    let want = [
        "2026-11-27T09:00:00Z",
        "2026-12-02T05:00:00Z",
        "2026-12-03T05:00:00Z",
    ]
    .map(at);
    assert_eq!(slots, want);
    let line = |country, lang| format_slots(&slots[..1], ALMATY, country, lang, 60).unwrap();
    assert_eq!(
        line(Some("DE"), "en"),
        ["Fri 27 Nov 10:00 (Berlin) / 14:00–15:00 Almaty"]
    );
    assert_eq!(line(None, "ru"), ["Fri 27 Nov 14:00–15:00 Алматы (UTC+05)"]);

    let berlin = free_slots(&busy(), at(NOW), ALMATY, Some("Europe/Berlin"), &rules).unwrap();
    let hour = |t: &Timestamp| local(*t, "Europe/Berlin").unwrap().hour();
    assert!(berlin.iter().all(|s| (9..=17).contains(&hour(s))));
    assert_eq!(berlin[1], at("2026-12-02T08:00:00Z")); // 13:00 in Almaty, 09:00 in Berlin
}

#[test]
fn booking_pages_and_the_secret_calendar() {
    let link = "https://calendly.com/acme/30min";
    assert_eq!(booking_links(&format!("Pick a time: {link}."), &[]), [link]);

    let url = Some("https://cal.example/secret.ics");
    let web = FakeTransport::default().on("cal.example", 200, "text/calendar", &fixture("busy.ics"));
    let calendar = BusyCalendar::new(&web);
    assert_eq!(calendar.load(url, ALMATY, at(NOW)).unwrap().unwrap().len(), 3);
    let lines = calendar
        .slot_lines(url, at(NOW), ALMATY, Some("DE"), "en")
        .unwrap()
        .unwrap();
    assert_eq!(lines.len(), 3);
    assert_eq!(web.seen.borrow().len(), 1, "asked once in ten minutes");

    // times that could not be checked are never proposed
    web.set("cal.example", Ok((404, "", b"")));
    assert_eq!(BusyCalendar::new(&web).load(url, ALMATY, at(NOW)).unwrap(), None);
    web.set("cal.example", Err("timeout"));
    assert_eq!(
        BusyCalendar::new(&web)
            .slot_lines(url, at(NOW), ALMATY, None, "en")
            .unwrap(),
        None
    );
    assert_eq!(calendar.load(None, ALMATY, at(NOW)).unwrap(), None);
}

// --- triage

fn msg(text: &str) -> InMessage {
    InMessage {
        from_addr: "x@corp.example".into(),
        text: text.into(),
        ..InMessage::default()
    }
}

fn alerts() -> Vec<String> {
    list(&["hh.kz", "hh.ru"])
}

#[test]
fn rules_on_the_fixtures() {
    for (name, category) in [
        ("ack_greenhouse.eml", "ack"),
        ("rejection.eml", "rejection"),
        ("invite_ru.eml", "invite"),
        ("hh_alert.eml", "job_alert"),
    ] {
        assert_eq!(by_rules(&mail(name), &alerts()).unwrap().category, category);
    }
    assert_eq!(by_rules(&mail("screening.eml"), &alerts()), None);
    let invite = by_rules(&mail("invite_ru.eml"), &alerts()).unwrap();
    assert!(invite.topics.contains("interview_scheduling"));
    assert_eq!(invite.questions, ["Когда вам удобно созвониться на этой неделе?"]);
}

#[test]
fn a_rejection_wins_over_thanks_and_a_question_is_no_ack() {
    let t = by_rules(
        &msg("Thank you for applying. Unfortunately we will not be moving forward."),
        &[],
    );
    assert_eq!(t.unwrap().category, "rejection");
    assert_eq!(
        by_rules(&msg("Thank you for applying! What is your notice period?"), &[]),
        None
    );
}

#[test]
fn mail_that_is_not_about_jobs_stays_private() {
    let (ats, ignore) = (
        list(&["greenhouse-mail.io", "greenhouse.io", "lever.co"]),
        list(&["news.example"]),
    );
    let senders = Senders {
        ats_domains: &ats,
        alert_senders: &alerts(),
        ignore: &ignore,
    };
    let related = |m: &InMessage| triage::is_job_related(m, &senders, false);
    assert!(!related(&mail("personal.eml")));
    assert!(related(&mail("ack_greenhouse.eml")) && related(&mail("hh_alert.eml")));
    assert!(triage::is_job_related(&mail("personal.eml"), &senders, true));
    assert!(related(&msg("We are hiring a C++ engineer, interested?")));
    let newsletter = InMessage {
        auto: true,
        ..msg("Top 10 job tips")
    };
    let ignored = InMessage {
        from_addr: "a@news.example".into(),
        ..msg("hiring now")
    };
    assert!(!related(&newsletter) && !related(&ignored));
}

fn answer(questions: &[&str], topics: &[&str]) -> TriageOut {
    TriageOut {
        category: "screening_question".into(),
        questions: list(questions),
        topics: list(topics),
        summary: String::new(),
    }
}

#[test]
fn an_invented_question_is_dropped_and_topics_are_joined() {
    let out = answer(
        &["What is your notice period?", "Are you a Rust expert?"],
        &["visa"],
    );
    let t = check_llm(out, &mail("screening.eml"));
    assert_eq!(t.questions, ["What is your notice period?"]);
    assert!(
        ["compensation", "notice_period", "visa"]
            .iter()
            .all(|x| t.topics.contains(*x))
    );

    let t = check_llm(
        answer(&["Why?"], &[]),
        &msg("Please send us your CV and portfolio."),
    );
    assert!(t.category == "info_request" && t.questions.is_empty());
}

#[test]
fn without_an_llm() {
    assert_eq!(fallback(&mail("screening.eml")).category, "screening_question");
    let wrapped = fallback(&msg("Could you tell us your\nnotice period?"));
    assert_eq!(wrapped.questions, ["Could you tell us your notice period?"]);
    assert_eq!(fallback(&msg("Please send us your CV.")).category, "info_request");
    assert_eq!(fallback(&msg("FYI the office moves.")).category, "other");
}

#[test]
fn the_llm_is_asked_only_when_the_rules_cannot_tell() {
    let mut cfg = example();
    cfg.secrets = Secrets::new(HashMap::from([("GEMINI_API_KEY".into(), "k".into())]));
    cfg.llm.personal_on_training_providers = true; // the owner decides this
    let (conn, clock) = (memory_db(), FakeClock::new(NOW));
    let said = json!({"category": "Screening_question", "questions": ["What is your notice period?"], "summary": "s"});
    let said = json!({"choices": [{"message": {"content": said.to_string()}}]}).to_string();
    let web = FakeTransport::default().on("generativelanguage", 200, "application/json", said.as_bytes());
    let router = Router {
        sleep: |_: Duration| {},
        ..Router::new(&cfg, &conn, &clock, &web)
    };

    let ask = |m: &InMessage| triage::triage(Some(&router), m, &alerts()).unwrap();
    assert_eq!(ask(&mail("rejection.eml")).by, "rule:rejection");
    assert!(web.seen.borrow().is_empty());
    let t = ask(&mail("screening.eml"));
    assert_eq!(
        (t.by, t.category.as_str(), t.summary.as_str()),
        ("llm", "screening_question", "s")
    );
    assert_eq!(t.questions, ["What is your notice period?"]);

    web.set("generativelanguage", Ok((500, "", b"")));
    assert_eq!(ask(&mail("screening.eml")).by, "fallback");
    assert_eq!(
        triage::triage(None, &mail("screening.eml"), &alerts())
            .unwrap()
            .by,
        "fallback"
    );
}

fn starts(ics: &str, days: i64) -> Vec<String> {
    let since = at("2026-12-01T00:00:00Z");
    let until = since + jiff::SignedDuration::from_hours(24 * days);
    let events = jobpipe_mail::calendar::busy_times(ics, ALMATY, since, until).unwrap();
    events.iter().map(|e| e.start.to_string()).collect()
}

#[test]
fn a_recurring_event_is_busy_every_time_except_where_it_was_moved_or_dropped() {
    let ics = "BEGIN:VEVENT\nUID:s\nDTSTART;TZID=Europe/Berlin:20261019T100000\n\
        DTEND;TZID=Europe/Berlin:20261019T103000\nRRULE:FREQ=WEEKLY\nEXDATE;TZID=Europe/Berlin:20261214T100000\n\
        END:VEVENT\nBEGIN:VEVENT\nUID:s\nRECURRENCE-ID;TZID=Europe/Berlin:20261221T100000\n\
        DTSTART;TZID=Europe/Berlin:20261222T150000\nEND:VEVENT\n";
    // the hour in Berlin stays, whatever its clock did in October
    let want = [
        "2026-12-07T09:00:00Z",
        "2026-12-28T09:00:00Z",
        "2026-12-22T14:00:00Z",
    ];
    assert_eq!(starts(ics, 30), want);
}

#[test]
fn an_event_is_read_in_the_zone_it_names() {
    let start = |zone: &str| {
        let ics = format!("BEGIN:VEVENT\nUID:z\nDTSTART;TZID={zone}:20261201T100000\nEND:VEVENT\n");
        parse_ics(&ics, ALMATY).unwrap()[0].start.to_string()
    };
    for (zone, hour) in [
        ("W. Europe Standard Time", "09"),
        ("\"Eastern Standard Time\"", "15"),
        ("/example.org/Europe/Berlin", "09"),
        ("Europe/Berlin", "09"),
        ("/x/../../etc", "05"),
        ("Nowhere Time", "05"),
    ] {
        assert_eq!(start(zone), format!("2026-12-01T{hour}:00:00Z"), "{zone}");
    }
}
