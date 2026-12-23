//! The owner's commands, taps and texts (`bot/app.py: build_dispatcher`). Only the owner's updates come here, see
//! [`crate::poll::Polling`].

use std::error::Error;
use std::sync::Arc;

use jobpipe_core::notifier::Buttons;
use jobpipe_core::pystr::{head, int, split};

use crate::poll::{Api, ApiError, CallbackQuery, Command, Event, Message};
use crate::service::Service;

type Done = Result<(), Box<dyn Error>>;

pub const COMMANDS: [(&str, &str); 19] = [
    ("todo", "Разобрать вакансии по одной"),
    ("pending", "Заявки, которые ждут тебя"),
    ("failures", "Что не вышло с прошлой сводки"),
    ("protected", "Protected-вакансии, отдельная очередь"),
    ("questions", "Вопросы из форм, по одному"),
    ("status", "Состояние системы"),
    ("shortlist", "Лучшие вакансии"),
    ("funnel", "Воронка"),
    ("sources", "Источники"),
    ("rate", "Оценить разметку"),
    ("inbox", "Переписка с рекрутерами"),
    ("wa", "Сообщение из WhatsApp: /wa номер, дальше текст"),
    ("view", "Показать окна браузера воркера на ноуте"),
    ("hide", "Спрятать окна браузера воркера"),
    ("mute", "Тишина: не отвлекать (/mute 2h)"),
    ("unmute", "Снять тишину"),
    ("pause", "Стоп всех внешних действий"),
    ("resume", "Снять паузу"),
    ("help", "Список команд"),
];

pub const HELP: &str = "\
Команды:\n\
/todo — вакансии, которые ждут решения, по одной в одном сообщении (↩️ Вернуть — отменить)\n\
/pending — заявки, которые ждут тебя: отправить / не отправлять / ушла или нет\n\
/failures — что не вышло с прошлой сводки (сама сводка приходит с утренним дайджестом, не по одному)\n\
/protected — protected-компании отдельной очередью, от высшей оценки (в /todo их нет)\n\
/questions — вопросы из форм без ответа в базе, каждый задаётся один раз (🤖 LLM — ответ из базы)\n\
📌 Закреплённое сообщение — сводка, обновляется само\n\
/status — очередь, запуски, LLM, источники, пауза\n\
/shortlist — лучшие вакансии после разметки\n\
/funnel — сколько вакансий и заявок на каждом этапе\n\
/sources — последний запуск каждого источника\n\
/rate — оценить случайную разметку (👍/👎), считает % согласия\n\
/wa <номер или имя> + текст — сообщение рекрутера из WhatsApp, черновик придёт ссылкой wa.me\n\
/inbox — переписка с рекрутерами; черновики ответов ждут кнопки «В черновики»\n\
/protect <компания> · /unprotect <компания> — protected pool\n\
/dryrun <платформа> on|off — DRY_RUN для подачи\n\
/reload — перечитать конфиг\n\
/view, /hide — показать или спрятать окна браузера воркера на ноуте\n\
/mute [срок] — тишина: сообщения придерживаю (придут одним списком), окна воркера не показываю; /mute 30m · 2h · до 18:00, без срока 2 ч, не больше суток\n\
/unmute — снять тишину, придержанное придёт сразу\n\
/pause — остановить все внешние действия и текущие задачи (≤10 с)\n\
/resume — снять паузу\n\
";

pub fn handle(service: &Arc<Service>, api: &Api, event: Event) -> Done {
    let chat = Chat { service, api };
    match event {
        Event::Message(m) => chat.message(&m),
        Event::Callback(tap) => chat.tap(&tap),
    }
}

struct Chat<'a> {
    service: &'a Arc<Service>,
    api: &'a Api,
}

/// `action:rowid` of a button.
fn action_and_id(data: &str) -> Result<(&str, i64), String> {
    let bad = || format!("a button with {data:?}");
    let (action, id) = data.split_once(':').ok_or_else(bad)?;
    Ok((action, int(id).ok_or_else(bad)?))
}

impl Chat<'_> {
    fn say(&self, to: &Message, text: &str) -> Done {
        self.send(to, text, &Buttons::new(), true)
    }

    /// `preview`: Telegram may show the first link's page under the text.
    fn send(&self, to: &Message, text: &str, buttons: &Buttons, preview: bool) -> Done {
        self.api.send_message(to.chat.id, text, buttons, preview)?;
        Ok(())
    }

    fn message(&self, m: &Message) -> Done {
        match m
            .command()
            .filter(|c| c.mention.is_none_or(|name| self.api.is_me(name)))
        {
            Some(c) if self.command(m, &c)? => Ok(()),
            _ => self.text(m),
        }
    }

    /// False: there is no such command.
    fn command(&self, m: &Message, c: &Command) -> Result<bool, Box<dyn Error>> {
        let s = self.service;
        let quiet = |text: String| self.send(m, &text, &Buttons::new(), false);
        let card = |(text, buttons): (String, Buttons)| self.send(m, &text, &buttons, false);
        match c.name {
            "start" | "help" => self.say(m, HELP),
            "status" => self.say(m, &s.status()?),
            "failures" => self.say(m, &s.failures()?),
            "view" => self.say(m, &s.view(true)?),
            "hide" => self.say(m, &s.view(false)?),
            "mute" => self.say(m, &s.mute(c.args)?),
            "unmute" => self.say(m, &s.unmute()?),
            "pause" => self.say(m, &s.pause()?),
            "resume" => self.say(m, &s.resume()?),
            "protect" => self.say(m, &s.protect(c.args)?),
            "unprotect" => self.say(m, &s.unprotect(c.args)?),
            "dryrun" => {
                let mut words = split(c.args);
                let mut word = || words.next().unwrap_or("");
                self.say(m, &s.dryrun(word(), word())?)
            }
            "sources" => self.say(m, &s.sources()?),
            "shortlist" => quiet(s.shortlist()?),
            "funnel" => self.say(m, &s.funnel()?),
            "reload" => self.say(m, &s.reload()?),
            "rate" => match s.rate_next()? {
                Some(next) => card(next),
                None => self.say(
                    m,
                    "Нечего оценивать: размеченных вакансий нет или все уже оценены.",
                ),
            },
            "questions" => {
                let (text, buttons) = s.question("next", 0, None)?;
                self.send(m, &text, &buttons, true)
            }
            "pending" => card(s.pending("next", 0)?),
            "protected" => card(s.todo("top", 0, true)?),
            "todo" => card(s.todo("next", 0, false)?),
            "wa" => quiet(s.whatsapp(if m.text.is_some() { c.args } else { "" })?),
            "inbox" => quiet(s.inbox()?),
            _ => return Ok(false),
        }?;
        Ok(true)
    }

    /// Plain text: the answer to a form question, a code, the value for a pending «✍️ Заполнить», else a hint.
    fn text(&self, m: &Message) -> Done {
        let Some(text) = m.text.as_deref().filter(|t| !t.is_empty()) else {
            return Ok(());
        };
        let s = self.service;
        // «✍️ Текстом» on a question is an explicit request: it wins over a code prompt
        if s.question_text_pending()? {
            let (text, buttons) = s.question_text(text)?;
            self.send(m, &text, &buttons, true)
        } else if s.code_pending()? {
            self.say(m, &s.take_owner_code(text)?)
        } else if s.fill_pending()? {
            let (text, buttons) = s.fill(text)?;
            self.send(m, &text, &buttons.unwrap_or_default(), false)
        } else {
            self.say(m, "Не понял. /help — список команд.")
        }
    }

    fn tap(&self, tap: &CallbackQuery) -> Done {
        let s = self.service;
        let Some((queue, rest)) = tap.data.as_deref().and_then(|d| d.split_once(':')) else {
            return Ok(());
        };
        match queue {
            "p" => {
                let (action, id) = action_and_id(rest)?;
                if action == "shot" {
                    return self.screenshot(tap, id); // the card stays as it is
                }
                self.show_in_place(tap, &s.pending(action, id)?)
            }
            "t" | "tp" => {
                let (action, id) = action_and_id(rest)?;
                self.show_in_place(tap, &s.todo(action, id, queue == "tp")?)
            }
            "u" => {
                let (action, id) = action_and_id(rest)?;
                self.show_in_place(tap, &s.undo(action, id)?)
            }
            "q" => self.question(tap, rest),
            "c" => {
                let result = s.code_decision(rest.split(':').next().unwrap_or(""))?;
                self.notice(tap, &result)?;
                self.append_result(tap, &result)
            }
            "d" => {
                s.refresh_dashboard_soon();
                Ok(self.api.answer_callback(tap, "Обновлено")?)
            }
            "j" => self.job(tap, rest),
            "a" | "s" => {
                let (action, id) = action_and_id(rest)?;
                let result = match queue {
                    "a" => s.app_action(action, id)?,
                    _ => s.submit_decision(action, id)?,
                };
                self.notice(tap, &result)?;
                self.append_result(tap, &result)
            }
            "m" => {
                let (action, id) = action_and_id(rest)?;
                let result = s.message_decision(action, id)?;
                self.notice(tap, &result)?;
                if action != "save" {
                    return self.append_result(tap, &result);
                }
                // the draft still waits: its other buttons stay
                let Some(m) = &tap.message else {
                    return Ok(());
                };
                self.api.edit_buttons(m, &s.message_buttons(id)?)?;
                self.say(m, &result)
            }
            "r" => self.rate(tap, rest),
            _ => Ok(()),
        }
    }

    /// The first words of the result over the chat.
    fn notice(&self, tap: &CallbackQuery, result: &str) -> Result<(), ApiError> {
        self.api.answer_callback(tap, head(result, 190))
    }

    /// The tapped message becomes the next card; the pinned dashboard stays and a new message opens.
    fn show_in_place(&self, tap: &CallbackQuery, (text, buttons): &(String, Buttons)) -> Done {
        self.api.answer_callback(tap, "")?;
        let Some(m) = &tap.message else {
            return Ok(());
        };
        let pinned = m.text.as_deref().is_some_and(|t| t.starts_with('📌'));
        // too old to edit, or unchanged: sent instead
        if pinned || self.api.edit_text(m, text, buttons, false).is_err() {
            self.send(m, text, buttons, false)?;
        }
        Ok(())
    }

    /// The card itself shows what happened: no new message to scroll past.
    fn append_result(&self, tap: &CallbackQuery, result: &str) -> Done {
        let Some(m) = &tap.message else {
            return Ok(());
        };
        let full = |t: &Option<String>| t.clone().filter(|t| !t.is_empty());
        let body = full(&m.text).or_else(|| full(&m.caption)).unwrap_or_default();
        let text = format!("{body}\n\n{result}");
        if self.api.edit_text(m, &text, &Buttons::new(), false).is_err() {
            self.api.edit_buttons(m, &Buttons::new())?;
            self.say(m, result)?;
        }
        self.service.refresh_dashboard_soon();
        Ok(())
    }

    /// The page after the click.
    fn screenshot(&self, tap: &CallbackQuery, id: i64) -> Done {
        let path = self.service.pending_screenshot(id)?;
        let none = if path.is_some() {
            ""
        } else {
            "Скриншота нет"
        };
        self.api.answer_callback(tap, none)?;
        if let (Some(path), Some(m)) = (path, &tap.message) {
            self.api
                .reply_photo(m, &path, "Страница после нажатия «отправить»")?;
        }
        Ok(())
    }

    fn question(&self, tap: &CallbackQuery, data: &str) -> Done {
        let bad = || format!("a button with {data:?}");
        let parts: Vec<&str> = data.split(':').collect();
        let number = |i: usize| parts.get(i).map(|n| int(n).ok_or_else(bad)).transpose();
        let (action, qid) = (parts[0], number(1)?.ok_or_else(bad)?);
        let card = self.service.question(action, qid, number(2)?)?;
        if action != "t" {
            return self.show_in_place(tap, &card);
        }
        self.api.answer_callback(tap, "")?;
        tap.message.as_ref().map_or(Ok(()), |m| self.say(m, &card.0))
    }

    /// Older job cards: the card shows the result and a «Вернуть» button.
    fn job(&self, tap: &CallbackQuery, data: &str) -> Done {
        let (action, id) = action_and_id(data)?;
        let result = self.service.job_action(action, id)?;
        self.notice(tap, &result)?;
        if let Some(m) = &tap.message {
            let mut undo = Buttons::new();
            if ["go", "draft", "skip"].contains(&action) {
                undo.push(vec![("↩️ Вернуть".into(), format!("u:{action}:{id}"))]);
            }
            let text = format!("{}\n\n{result}", m.text.as_deref().unwrap_or(""));
            if self.api.edit_text(m, &text, &undo, false).is_err() {
                self.send(m, &result, &Buttons::new(), false)?;
            }
        }
        self.service.refresh_dashboard_soon();
        Ok(())
    }

    fn rate(&self, tap: &CallbackQuery, data: &str) -> Done {
        let (vote, id) = action_and_id(data)?;
        let result = self.service.rate(vote, id)?;
        self.notice(tap, &result)?;
        let Some(m) = &tap.message else {
            return Ok(());
        };
        self.api.edit_buttons(m, &Buttons::new())?;
        match self.service.rate_next()? {
            Some((text, buttons)) => self.send(m, &text, &buttons, false),
            None => self.say(m, &format!("{result}\nВсё оценено.")),
        }
    }
}
