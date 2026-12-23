//! Recruiter messages (spec S5, ADR 0010): parsing, Gmail over IMAP and SMTP, interview invitations, triage.

pub mod calendar;
mod charset;
pub mod email_apply;
mod header;
pub mod imap;
pub mod inbox;
pub mod mail;
pub mod message;
mod mime;
pub mod net;
pub mod reply;
mod rfc822;
pub mod smtp;
pub mod triage;
