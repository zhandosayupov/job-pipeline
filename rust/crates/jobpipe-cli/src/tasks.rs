//! The queue's tasks around mail and form questions (`workers/handlers.py`).

use jobpipe_apply::kb::Kb;
use jobpipe_apply::questions;
use jobpipe_core::clock::Clock;
use jobpipe_core::config::Config;
use jobpipe_core::control::SideEffects;
use jobpipe_core::notifier::Notifier;
use jobpipe_core::queue::{Queue, Task};
use jobpipe_core::{Error, Result};
use jobpipe_mail::calendar::BusyCalendar;
use jobpipe_mail::email_apply;
use jobpipe_mail::inbox::{Inbox, mailbox_factory, put_draft};
use jobpipe_mail::smtp::{Outbox, SendError, gmail_smtp};
use jobpipe_services::llm::Router;
use jobpipe_services::runner::{TaskError, Tasks};
use rusqlite::Connection;

const NO_GMAIL: &str = "Gmail is not configured: GMAIL_APP_PASSWORD in secrets.env";
const NO_KB: &str = "knowledge base not available";

pub struct Mail<'a> {
    pub conn: &'a Connection,
    pub clock: &'a dyn Clock,
    pub cfg: &'a Config,
    pub router: &'a Router<'a>,
    pub notifier: &'a dyn Notifier,
    pub queue: &'a Queue<'a>,
    pub calendar: &'a BusyCalendar<'a>,
    pub kb: Option<&'a Kb>,
}

fn field<'t>(task: &'t Task, name: &str) -> std::result::Result<&'t str, TaskError> {
    let value = task.payload[name].as_str();
    value.ok_or_else(|| TaskError::Failed(format!("the task has no {name}")))
}

impl Mail<'_> {
    fn inbox(&self) -> Inbox<'_> {
        Inbox {
            conn: self.conn,
            clock: self.clock,
            cfg: self.cfg,
            kb: self.kb,
            router: Some(self.router),
            notifier: self.notifier,
            queue: self.queue,
            calendar: self.calendar,
            collector: None,
        }
    }

    fn need_kb(&self) -> std::result::Result<&Kb, TaskError> {
        self.kb.ok_or_else(|| TaskError::Failed(NO_KB.into()))
    }

    /// Puts an approved reply into Gmail's drafts, at most once.
    fn draft(
        &self,
        task: &Task,
        fx: &SideEffects,
        guard: &dyn Fn() -> Result<()>,
    ) -> std::result::Result<(), TaskError> {
        let (conv, key) = (field(task, "conv_id")?, field(task, "key")?);
        let mailbox = mailbox_factory(self.cfg, self.kb);
        let connect = || match &mailbox {
            Some(connect) => connect(),
            None => Err(Error::Config(NO_GMAIL.into())),
        };
        Ok(put_draft(
            self.conn,
            self.clock,
            self.cfg,
            self.kb,
            self.notifier,
            fx,
            &connect,
            guard,
            conv,
            key,
        )?)
    }

    /// The one message of an application by e-mail (ADR 0047).
    fn application(
        &self,
        task: &Task,
        fx: &SideEffects,
        guard: &dyn Fn() -> Result<()>,
    ) -> std::result::Result<(), TaskError> {
        // no knowledge base or no address is found out by `send`, which then releases the application
        let given = |a: &Option<String>| a.clone().filter(|a| !a.is_empty());
        let user = given(&self.cfg.settings.inbox.gmail_user)
            .or_else(|| self.kb.and_then(|kb| given(&kb.profile.email)))
            .unwrap_or_default();
        guard()?;
        let password = self
            .cfg
            .secrets
            .get("GMAIL_APP_PASSWORD")
            .unwrap_or("")
            .replace(' ', "");
        let connect = || {
            if password.is_empty() || user.is_empty() {
                return Err(SendError::NotSent(NO_GMAIL.into()));
            }
            Ok(Box::new(gmail_smtp(&user, &password)?) as Box<dyn Outbox>)
        };
        let app = field(task, "app_id")?;
        email_apply::send(
            self.conn,
            self.clock,
            self.kb,
            self.notifier,
            &connect,
            fx,
            app,
            &user,
            guard,
        )?;
        Ok(())
    }
}

impl Tasks for Mail<'_> {
    fn kinds(&self) -> &'static [&'static str] {
        &[
            "apply.email",
            "inbox.draft",
            "inbox.reply",
            "inbox.process",
            "question.llm",
        ]
    }

    fn run(
        &self,
        task: &Task,
        fx: &SideEffects,
        guard: &dyn Fn() -> Result<()>,
    ) -> std::result::Result<(), TaskError> {
        match &*task.kind {
            "apply.email" => self.application(task, fx, guard)?,
            "inbox.draft" => self.draft(task, fx, guard)?,
            // «Переделать»: a new draft and card
            "inbox.reply" => {
                self.need_kb()?;
                self.inbox().redraft(field(task, "conv_id")?)?;
            }
            // what another channel stored, within a minute instead of 15
            "inbox.process" => {
                guard()?;
                self.inbox().process(50)?;
            }
            _ => {
                let qid = task.payload["qid"].as_i64();
                let qid = qid.ok_or_else(|| TaskError::Failed("the task has no qid".into()))?;
                let kb = self.need_kb()?;
                questions::run_llm_task(self.conn, self.clock, self.cfg, qid, self.router, kb)?;
            }
        }
        Ok(())
    }
}
