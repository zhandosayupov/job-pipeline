//! What the owner's commands and taps do (`bot/app.py: BotService`). Every call opens its own connection, so a slow one
//! holds nobody up. `dispatch.rs` turns updates into these calls.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, LazyLock, PoisonError, RwLock};
use std::time::Duration;

use jiff::SignedDuration;
use jiff::civil::Date;
use jobpipe_apply::{cards, dashboard, limits, pending, protect, questions, status};
use jobpipe_core::clock::{Clock, hours_since, iso, local};
use jobpipe_core::config::{self, Config};
use jobpipe_core::control::{PAUSED, get_flag, is_paused, set_flag, stop_running};
use jobpipe_core::http::Transport;
use jobpipe_core::notifier::{Buttons, Telegram, mute};
use jobpipe_core::pystr::{PyRegex, head, strip};
use jobpipe_core::queue::Queue;
use jobpipe_core::{Error, Result, db, log};
use jobpipe_mail::inbox;
use jobpipe_services::failures;
use rusqlite::{Connection, OptionalExtension, Row};
use serde_json::{Value, json};

use crate::worker::{CODE_OFFERED, CODE_PENDING, CODE_SINCE, CODE_VALUE, VIEW_FLAG};

type Card = (String, Buttons);

/// A code prompt counts this long after the submit click (the worker waits 5 minutes): an old one must not swallow the
/// owner's next text.
const CODE_WAITS: SignedDuration = SignedDuration::from_mins(10);

pub struct Service {
    cfg: RwLock<Arc<Config>>,
    clock: Arc<dyn Clock + Send + Sync>,
    transport: Arc<dyn Transport + Send + Sync>,
    /// How long after a tap the pinned dashboard follows: one refresh for a burst of taps. None: never (tests).
    pub dashboard_after: Option<Duration>,
    dashboard_due: AtomicBool,
    /// From 0 up to 1: which card `/rate` shows.
    pub random: fn() -> f64,
}

/// Good enough to pick a card to look at.
fn random() -> f64 {
    let now = jiff::Timestamp::now().subsec_nanosecond();
    f64::from(now / 100 % 1_000_000) / 1e6
}

fn text(row: &Row, i: usize) -> rusqlite::Result<String> {
    Ok(row.get::<_, Option<String>>(i)?.unwrap_or_else(|| "None".into()))
}

/// Python's `round(100 * part / all)`.
fn percent(part: i64, all: i64) -> i64 {
    (100.0 * part as f64 / all as f64).round_ties_even() as i64
}

fn undo_answer(note: &str, buttons: &mut Buttons, qid: i64) {
    if note.starts_with('✅') {
        buttons.push(vec![("↩️ Отменить ответ".into(), format!("q:u:{qid}"))]);
    }
}

impl Service {
    pub fn new(
        cfg: Arc<Config>,
        clock: Arc<dyn Clock + Send + Sync>,
        transport: Arc<dyn Transport + Send + Sync>,
    ) -> Self {
        Self {
            cfg: RwLock::new(cfg),
            clock,
            transport,
            dashboard_after: Some(Duration::from_secs(3)),
            dashboard_due: AtomicBool::new(false),
            random,
        }
    }

    pub fn cfg(&self) -> Arc<Config> {
        self.cfg.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn clock(&self) -> &dyn Clock {
        &*self.clock
    }

    fn with<T>(&self, f: impl FnOnce(&Connection, &Config) -> Result<T>) -> Result<T> {
        let cfg = self.cfg();
        f(&db::open(&cfg.db_path)?, &cfg)
    }

    fn with_queue<T>(&self, f: impl FnOnce(&Connection, &Config, &Queue) -> Result<T>) -> Result<T> {
        self.with(|conn, cfg| {
            let queue = Queue {
                conn,
                clock: self.clock(),
                cfg: &cfg.settings.queue,
            };
            f(conn, cfg, &queue)
        })
    }

    fn today(&self, cfg: &Config) -> Result<Date> {
        Ok(local(self.clock.now(), &cfg.settings.timezone)?.date())
    }

    /// Straight to the owner, past the mute mode. None when Telegram is not configured.
    fn telegram(&self, cfg: &Config) -> Option<Telegram<'_>> {
        let telegram = &cfg.settings.telegram;
        Some(Telegram {
            transport: &*self.transport,
            token: cfg
                .secrets
                .get(&telegram.token_env)
                .filter(|t| !t.is_empty())?
                .into(),
            chat_id: telegram.owner_id.filter(|id| *id != 0)?,
            sleep: std::thread::sleep,
        })
    }

    // --- the system ------------------------------------------------------------------------------------------------

    pub fn status(&self) -> Result<String> {
        self.with_queue(|conn, cfg, queue| {
            let tz = &cfg.settings.timezone;
            status::render(&status::gather(conn, self.clock(), queue, tz, &cfg.db_path)?)
        })
    }

    /// What the next digest will say about failed applications (ADR 0038).
    pub fn failures(&self) -> Result<String> {
        self.with(|conn, _| {
            let since = failures::window_start(conn, self.clock())?;
            let text = failures::summary(conn, &since, &iso(self.clock.now()))?;
            Ok(text.unwrap_or_else(|| "С прошлой сводки ничего не упало.".into()))
        })
    }

    pub fn view(&self, on: bool) -> Result<String> {
        let value = if on { "1" } else { "0" };
        self.with(|conn, _| set_flag(conn, self.clock(), VIEW_FLAG, value, "owner"))?;
        Ok(if on {
            "👀 Окна браузера воркера появятся на экране ноута в течение минуты (после текущей задачи). \
             Спрятать: /hide"
        } else {
            "🙈 Окна браузера воркера уйдут с экрана в течение минуты."
        }
        .into())
    }

    pub fn pause(&self) -> Result<String> {
        let report = self.with(|conn, cfg| {
            set_flag(conn, self.clock(), PAUSED, "1", "owner")?;
            let grace = Duration::try_from_secs_f64(cfg.settings.runner.kill_grace_s)
                .map_err(|e| Error::Config(format!("runner.kill_grace_s: {e}")))?;
            stop_running(conn, self.clock(), grace, None, &mut |d| std::thread::sleep(d))
        })?;
        let stopped = match (report.terminated.len(), report.killed.len()) {
            (0, _) => "Активных задач не было.".into(),
            (n, 0) => format!("Остановлено процессов: {n}"),
            (n, forced) => format!("Остановлено процессов: {n} (из них принудительно: {forced})"),
        };
        Ok(format!(
            "Пауза включена. Остановка заняла {:?} с.\n{stopped}\n\
             Новые запуски будут сразу завершаться, пока не скажешь /resume.",
            report.elapsed_s
        ))
    }

    pub fn resume(&self) -> Result<String> {
        self.with(|conn, _| {
            let was = is_paused(conn)?;
            set_flag(conn, self.clock(), PAUSED, "0", "owner")?;
            Ok(if was {
                "Пауза снята."
            } else {
                "Паузы и не было."
            }
            .into())
        })
    }

    /// Quiet on (ADR 0037): messages are held and come as one digest, the worker shows no window.
    pub fn mute(self: &Arc<Self>, arg: &str) -> Result<String> {
        let (now, cfg) = (self.clock.now(), self.cfg());
        let tz = &cfg.settings.timezone;
        let end = match mute::parse(arg, now, tz) {
            Err(Error::Invalid(_)) => {
                return Ok(
                    "Не понял срок. Примеры: /mute · /mute 30m · /mute 2h · /mute 1.5ч · /mute до 18:00 \
                           (без срока — 2 часа, не больше суток)."
                        .into(),
                );
            }
            end => end?,
        };
        self.with(|conn, _| mute::start(conn, self.clock(), end))?;
        self.refresh_dashboard_soon();
        Ok(format!(
            "🔕 Тишина до {} ({}). Сообщения придержу и пришлю одним списком, \
             окна браузера воркера не покажу: если сайт потребует капчу, заявка не отправится и вернётся \
             в очередь позже. Ответы на твои команды идут как обычно. /unmute — вернуть сразу.",
            local(end, tz)?.strftime("%H:%M"),
            mute::span(end.duration_since(now))
        ))
    }

    pub fn unmute(self: &Arc<Self>) -> Result<String> {
        let (was, held) = self.with(|conn, _| {
            let was = mute::until(conn, self.clock())?.is_some();
            let held = mute::held_count(conn)?;
            mute::stop(conn, self.clock())?;
            Ok((was, held))
        })?;
        self.release_held();
        self.refresh_dashboard_soon(); // the pin drops its «тишина» line even when nothing was held
        Ok(match (was, held) {
            (false, 0) => "Тишины и не было.".into(),
            (false, _) => "Тишины и не было. Придержанное отправлено.".into(),
            (true, 0) => "🔔 Тишина снята.".into(),
            (true, n) => {
                format!("🔔 Тишина снята. Придержано сообщений: {n}, список пришёл отдельным сообщением.")
            }
        })
    }

    /// The quiet may have ended by itself: what was held goes out as one digest and the pinned dashboard drops its
    /// «тишина» line. Called every minute, and by /unmute at once.
    pub fn release_held(&self) {
        let cfg = self.cfg();
        let Some(telegram) = self.telegram(&cfg) else {
            return;
        };
        let done = self.with(|conn, cfg| {
            if mute::is_muted(conn, self.clock())? {
                return Ok(false);
            }
            let over = get_flag(conn, mute::MUTE_UNTIL)?.is_some_and(|v| !v.is_empty());
            let sent = mute::release(conn, self.clock(), &telegram, &cfg.settings.timezone)?;
            if over {
                mute::stop(conn, self.clock())?; // it ran out by itself
            }
            Ok(over || sent > 0)
        });
        match done {
            Ok(true) => self.refresh_dashboard(),
            Ok(false) => {}
            Err(e) => log::error(
                "bot",
                "held messages could not be released",
                json!({"error": e.to_string()}),
            ),
        }
    }

    pub fn reload(&self) -> Result<String> {
        let cfg = Arc::new(config::load(&self.cfg().home)?);
        *self.cfg.write().unwrap_or_else(PoisonError::into_inner) = cfg;
        Ok("Конфиг перечитан. (Задачи по таймерам и так читают его при каждом запуске.)".into())
    }

    pub fn dryrun(&self, platform: &str, value: &str) -> Result<String> {
        if platform.is_empty() || !matches!(value, "on" | "off") {
            return Ok("Использование: /dryrun <платформа> on|off   (например /dryrun hh off)".into());
        }
        let on = value == "on";
        let (key, flag) = (format!("dry_run.{platform}"), if on { "1" } else { "0" });
        self.with(|conn, _| set_flag(conn, self.clock(), &key, flag, "owner"))?;
        let now = if on {
            "включён — формы только заполняются"
        } else {
            "выключен"
        };
        Ok(format!("DRY_RUN для {platform}: {now}."))
    }

    /// For `/healthz`.
    pub fn health(&self) -> Result<Value> {
        let conn = db::open_any_schema(&self.cfg().db_path)?;
        let sql = "SELECT COALESCE(MAX(version), 0) FROM schema_migrations";
        let version: i64 = conn.query_row(sql, [], |r| r.get(0))?;
        Ok(json!({
            "ok": version == db::SCHEMA_VERSION,
            "version": env!("CARGO_PKG_VERSION"),
            "schema": version,
            "schema_latest": db::SCHEMA_VERSION,
            "paused": is_paused(&conn)?,
        }))
    }

    // --- the pinned dashboard --------------------------------------------------------------------------------------

    /// After a tap, in the background: the next card shows at once, the counting comes later.
    pub fn refresh_dashboard_soon(self: &Arc<Self>) {
        let Some(delay) = self.dashboard_after else {
            return;
        };
        if self.dashboard_due.swap(true, SeqCst) {
            return;
        }
        let it = self.clone();
        let run = move || {
            std::thread::sleep(delay);
            it.dashboard_due.store(false, SeqCst);
            it.refresh_dashboard();
        };
        if std::thread::Builder::new()
            .name("dashboard".into())
            .spawn(run)
            .is_err()
        {
            self.dashboard_due.store(false, SeqCst);
        }
    }

    pub fn refresh_dashboard(&self) {
        let cfg = self.cfg();
        let Some(telegram) = self.telegram(&cfg) else {
            return;
        };
        if let Err(e) = self.with(|conn, cfg| dashboard::refresh(conn, cfg, self.clock(), &telegram)) {
            log::error("bot", "dashboard refresh failed", json!({"error": e.to_string()}));
        }
    }

    // --- protected companies, lists --------------------------------------------------------------------------------

    pub fn protect(&self, names: &str) -> Result<String> {
        if strip(names).is_empty() {
            return Ok("Использование: /protect <компания>, или несколько через «;»".into());
        }
        let lines = self.with(|conn, cfg| {
            let (dir, today) = (cfg.home.join("config"), self.today(cfg)?);
            let names = names.split([';', '\n']).map(strip).filter(|n| !n.is_empty());
            names
                .map(|name| {
                    let added = protect::protect(&dir, conn, self.clock(), today, name)?;
                    let what = if added {
                        "добавлена в protected."
                    } else {
                        "уже в protected."
                    };
                    Ok(format!("🛡 {name}: {what}"))
                })
                .collect::<Result<Vec<_>>>()
        })?;
        if lines.is_empty() {
            return Ok("Использование: /protect <компания>".into());
        }
        Ok(lines.join("\n"))
    }

    pub fn unprotect(&self, name: &str) -> Result<String> {
        if strip(name).is_empty() {
            return Ok("Использование: /unprotect <компания>".into());
        }
        let removed = self.with(|conn, cfg| {
            let dir = cfg.home.join("config");
            protect::unprotect(&dir, conn, self.clock(), self.today(cfg)?, name)
        })?;
        Ok(if removed {
            format!("{name}: убрана из protected.")
        } else {
            format!("{name}: в protected её нет.")
        })
    }

    pub fn sources(&self) -> Result<String> {
        let lines = self.with(|conn, _| {
            let mut q = conn.prepare(
                "SELECT s.source, s.status, s.fetched, s.new, s.kept, s.error FROM source_runs s \
                 JOIN (SELECT source, MAX(id) id FROM source_runs GROUP BY source) m ON m.id = s.id ORDER BY s.source",
            )?;
            let rows = q.query_map([], |r| {
                let status = text(r, 1)?;
                let error: Option<String> = r.get(5)?;
                let error = error.and_then(|e| {
                    let all: Vec<String> = serde_json::from_str(&e).ok()?;
                    Some(format!(" — {}", head(all.first()?, 80)))
                });
                Ok(format!(
                    "{} {}: {status}, получено {}, новых {}, прошло {}{}",
                    if status == "ok" { "✅" } else { "⚠️" },
                    text(r, 0)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    error.unwrap_or_default()
                ))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        if lines.is_empty() {
            return Ok("Источники ещё не запускались.".into());
        }
        Ok(format!("Источники (последний запуск):\n{}", lines.join("\n")))
    }

    pub fn shortlist(&self) -> Result<String> {
        let lines = self.with(|conn, _| {
            let mut q = conn.prepare(
                "SELECT company, title, url, protected, json_extract(data_json, '$.label.score') AS score \
                 FROM jobs WHERE state = 'shortlisted' ORDER BY protected DESC, score DESC LIMIT 15",
            )?;
            let rows = q.query_map([], |r| {
                let shield = if r.get::<_, i64>(3)? != 0 { "🛡 " } else { "" };
                let score = r.get::<_, Option<i64>>(4)?.filter(|s| *s != 0);
                let score = score.map_or("?".into(), |s| s.to_string());
                Ok(format!(
                    "{shield}{score} · {} — {}\n  {}",
                    text(r, 0)?,
                    text(r, 1)?,
                    text(r, 2)?
                ))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        if lines.is_empty() {
            return Ok("Шортлист пуст.".into());
        }
        Ok(format!("Шортлист:\n{}", lines.join("\n")))
    }

    pub fn funnel(&self) -> Result<String> {
        let (jobs, apps, (up, rated)) = self.with(|conn, _| {
            let count = |table: &str| -> Result<Vec<(String, i64)>> {
                let sql = format!("SELECT state, COUNT(*) FROM {table} GROUP BY state ORDER BY state");
                let mut q = conn.prepare(&sql)?;
                let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
                Ok(rows.collect::<rusqlite::Result<_>>()?)
            };
            Ok((count("jobs")?, count("applications")?, cards::agreement(conn)?))
        })?;
        let of =
            |all: &[(String, i64)], state: &str| all.iter().find(|(s, _)| s == state).map_or(0, |(_, n)| *n);
        let sum = |states: &[&str]| states.iter().map(|s| of(&apps, s)).sum::<i64>();
        let order = [
            "discovered",
            "prefiltered",
            "labeled",
            "shortlisted",
            "skipped",
            "dropped",
            "closed",
        ];
        let seen = order.iter().map(|s| (*s, of(&jobs, s))).filter(|(_, n)| *n > 0);
        let seen: Vec<String> = seen.map(|(s, n)| format!("{s} {n}")).collect();
        let sent: Vec<String> = apps.iter().map(|(s, n)| format!("{s} {n}")).collect();
        let sent = if sent.is_empty() {
            "нет".into()
        } else {
            sent.join(", ")
        };
        let mut lines = vec![
            format!("Вакансии: {}", seen.join(", ")),
            format!("Заявки: {sent}"),
        ];
        let answered = sum(&["replied", "screening", "interview", "offer"]);
        let all = answered + sum(&["applied", "rejected", "ghosted"]);
        if all > 0 {
            lines.push(format!(
                "Отклики: {all} · ответили {answered} ({}%) · интервью {} · отказ {} · тишина {}",
                percent(answered, all),
                sum(&["interview", "offer"]),
                of(&apps, "rejected"),
                of(&apps, "ghosted")
            ));
        }
        if rated > 0 {
            lines.push(format!(
                "Оценка разметки: согласен {up}/{rated} ({}%)",
                percent(up, rated)
            ));
        }
        Ok(lines.join("\n"))
    }

    // --- cards -----------------------------------------------------------------------------------------------------

    pub fn job_action(&self, action: &str, rowid: i64) -> Result<String> {
        self.with(|conn, cfg| cards::handle_job_action(conn, self.clock(), cfg, action, rowid))
    }

    /// A tap on the card of /todo or /protected (go, draft, skip, later, next); returns the next card of that queue.
    pub fn todo(self: &Arc<Self>, action: &str, rowid: i64, protected: bool) -> Result<Card> {
        let card = self.with(|conn, cfg| {
            let (mut note, mut undo) = (String::new(), None);
            match action {
                "top" => cards::todo_restart(conn, protected)?, // the command: from the highest score again
                "later" => {
                    cards::todo_later(conn, self.clock(), rowid)?;
                    let sql = "SELECT company, title FROM jobs WHERE rowid = ?";
                    let job = conn.query_row(sql, [rowid], |r| Ok((text(r, 0)?, text(r, 1)?)));
                    if let Some((company, title)) = job.optional()? {
                        note = format!("➡️ {company} — {title}: в конец очереди.");
                    }
                    undo = Some((action, rowid));
                }
                "go" | "draft" | "skip" => {
                    note = cards::handle_job_action(conn, self.clock(), cfg, action, rowid)?;
                    undo = Some((action, rowid));
                }
                _ => {}
            }
            cards::todo_card(conn, self.clock(), cfg, &note, undo, protected)
        })?;
        self.refresh_dashboard_soon();
        Ok(card)
    }

    pub fn undo(self: &Arc<Self>, action: &str, rowid: i64) -> Result<Card> {
        let card = self.with(|conn, cfg| {
            let note = cards::undo_job_action(conn, self.clock(), cfg, action, rowid)?;
            let sql = "SELECT protected FROM jobs WHERE rowid = ?";
            let protected: Option<bool> = conn.query_row(sql, [rowid], |r| r.get(0)).optional()?;
            cards::todo_card(conn, self.clock(), cfg, &note, None, protected.unwrap_or(false))
        })?;
        self.refresh_dashboard_soon();
        Ok(card)
    }

    pub fn pending(self: &Arc<Self>, action: &str, rowid: i64) -> Result<Card> {
        let card = self.with_queue(|conn, _, queue| {
            let note = match action {
                "next" => String::new(),
                _ => pending::pending_action(conn, self.clock(), queue, action, rowid)?,
            };
            pending::pending_card(conn, &note)
        })?;
        self.refresh_dashboard_soon();
        Ok(card)
    }

    pub fn pending_screenshot(&self, rowid: i64) -> Result<Option<PathBuf>> {
        let path = self.with(|conn, _| limits::pending_screenshot(conn, rowid))?;
        Ok(path.map(PathBuf::from))
    }

    pub fn app_action(&self, action: &str, rowid: i64) -> Result<String> {
        self.with(|conn, _| cards::handle_app_action(conn, self.clock(), action, rowid))
    }

    pub fn submit_decision(&self, action: &str, rowid: i64) -> Result<String> {
        self.with_queue(|conn, _, queue| pending::owner_decision(conn, self.clock(), queue, action, rowid))
    }

    pub fn rate_next(&self) -> Result<Option<Card>> {
        self.with(|conn, _| cards::next_rating_card(conn, (self.random)()))
    }

    pub fn rate(&self, vote: &str, rowid: i64) -> Result<String> {
        self.with(|conn, _| cards::record_rating(conn, self.clock(), rowid, vote))
    }

    // --- questions of forms (ADR 0030) -----------------------------------------------------------------------------

    /// A tap on the message of the question queue; returns the next question for the same message. `t` (answer with
    /// text) returns a prompt without buttons: the next text answers it.
    pub fn question(self: &Arc<Self>, action: &str, qid: i64, idx: Option<i64>) -> Result<Card> {
        if action == "t" {
            let prompt = self.with(|conn, _| questions::ask_text(conn, self.clock(), qid))?;
            return Ok((prompt, Buttons::new()));
        }
        let card = self.with_queue(|conn, cfg, queue| {
            let (clock, mut note) = (self.clock(), String::new());
            match (action, idx) {
                ("a", idx) => {
                    let sql = "SELECT options_json FROM questions WHERE id = ?";
                    let raw: Option<Option<String>> = conn.query_row(sql, [qid], |r| r.get(0)).optional()?;
                    let raw = raw.flatten().filter(|r| !r.is_empty()).unwrap_or("[]".into());
                    let options: Vec<String> = serde_json::from_str(&raw)
                        .map_err(|e| Error::Invalid(format!("options of question {qid}: {e}")))?;
                    let picked = idx
                        .and_then(|i| usize::try_from(i).ok())
                        .and_then(|i| options.get(i));
                    note = match picked {
                        Some(option) => questions::answer(conn, clock, cfg, qid, option, true)?,
                        None => "Вариант не найден.".into(),
                    };
                }
                ("m", Some(idx)) => questions::toggle(conn, clock, qid, idx)?,
                ("md", _) => note = questions::answer_selection(conn, clock, cfg, qid)?,
                ("n", _) => questions::later(conn, clock, qid)?,
                ("l", _) => {
                    note = questions::queue_llm(conn, clock, qid)?;
                    questions::queue_llm_task(conn, queue, qid)?;
                }
                ("x", _) => note = questions::skip(conn, clock, qid)?,
                ("u", _) => note = questions::undo(conn, clock, cfg, qid)?,
                _ => {}
            }
            let (text, mut buttons) = questions::next_card(conn, clock, cfg, &note)?;
            if action == "a" {
                undo_answer(&note, &mut buttons, qid);
            }
            Ok((text, buttons))
        })?;
        self.refresh_dashboard_soon();
        Ok(card)
    }

    pub fn question_text_pending(&self) -> Result<bool> {
        self.with(|conn, _| Ok(questions::awaiting_text(conn)?.is_some()))
    }

    pub fn question_text(self: &Arc<Self>, answer: &str) -> Result<Card> {
        let card = self.with(|conn, cfg| {
            let clock = self.clock();
            let Some(qid) = questions::awaiting_text(conn)? else {
                return Ok(None);
            };
            let word = strip(answer).to_lowercase();
            let note = if ["отмена", "/cancel", "cancel"].contains(&&*word) {
                set_flag(conn, clock, questions::TEXT_FLAG, "", "owner")?;
                "Ок, вопрос остаётся открытым.".into()
            } else {
                questions::answer(conn, clock, cfg, qid, answer, true)?
            };
            let (text, mut buttons) = questions::next_card(conn, clock, cfg, &note)?;
            undo_answer(&note, &mut buttons, qid);
            Ok(Some((text, buttons)))
        })?;
        let Some(card) = card else {
            return Ok(("Нет вопроса, который ждёт ответа.".into(), Buttons::new()));
        };
        self.refresh_dashboard_soon();
        Ok(card)
    }

    // --- a code a site has mailed ----------------------------------------------------------------------------------

    pub fn code_pending(&self) -> Result<bool> {
        self.with(|conn, _| {
            let since = get_flag(conn, CODE_SINCE)?.unwrap_or_default();
            let waits = get_flag(conn, CODE_PENDING)?.is_some_and(|url| !url.is_empty());
            Ok(waits && since >= iso(self.clock.now() - CODE_WAITS))
        })
    }

    pub fn take_owner_code(&self, text: &str) -> Result<String> {
        let code: String = text.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
        if !(4..=10).contains(&code.len()) || !code.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Ok("Это не похоже на код. Пришли только код из письма (4–10 букв/цифр).".into());
        }
        self.with(|conn, _| set_flag(conn, self.clock(), CODE_VALUE, &code, "owner"))?;
        Ok("Ок, передал код воркеру — впишет и отправит. Результат придёт отдельным сообщением.".into())
    }

    pub fn code_decision(&self, action: &str) -> Result<String> {
        self.with(|conn, _| {
            let set = |flag, value: &str| set_flag(conn, self.clock(), flag, value, "owner");
            let offered = get_flag(conn, CODE_OFFERED)?.unwrap_or_default();
            set(CODE_OFFERED, "")?;
            if action == "ok" && !offered.is_empty() {
                set(CODE_VALUE, &offered)?;
                return Ok("✅ Ввожу код и отправляю заявку. Результат придёт отдельным сообщением.".into());
            }
            set(CODE_PENDING, "")?;
            Ok("Ок, код не ввожу: заявка не отправится.".into())
        })
    }

    // --- recruiter messages ----------------------------------------------------------------------------------------

    pub fn message_decision(&self, action: &str, rowid: i64) -> Result<String> {
        self.with_queue(|conn, cfg, queue| {
            inbox::message_decision(conn, self.clock(), queue, action, rowid, cfg)
        })
    }

    /// The buttons a draft that still waits has now.
    pub fn message_buttons(&self, rowid: i64) -> Result<Buttons> {
        self.with(|conn, _| {
            let sql = "SELECT id FROM conversations WHERE rowid = ? AND state = 'draft_ready'";
            let id: Option<String> = conn.query_row(sql, [rowid], |r| r.get(0)).optional()?;
            id.map_or(Ok(Buttons::new()), |id| inbox::card_buttons(conn, &id))
        })
    }

    pub fn fill_pending(&self) -> Result<bool> {
        self.with(|conn, _| inbox::fill_pending(conn, self.clock()))
    }

    pub fn fill(&self, text: &str) -> Result<(String, Option<Buttons>)> {
        self.with(|conn, _| inbox::fill_next(conn, self.clock(), text))
    }

    pub fn whatsapp(&self, raw: &str) -> Result<String> {
        self.with_queue(|conn, cfg, queue| inbox::whatsapp_inbound(conn, self.clock(), cfg, queue, raw))
    }

    /// /inbox the way the owner reads it: what needs an answer (interviews first), what looks like a newsletter, and
    /// what waits for the other side.
    pub fn inbox(&self) -> Result<String> {
        let cfg = self.cfg();
        let (rows, (clean, total)) = self.with(|conn, _| {
            let mut q = conn.prepare(
                "SELECT c.state, c.data_json, c.updated_at, j.company, j.title, m.category, m.from_addr, m.data_json \
                 FROM conversations c LEFT JOIN applications a ON a.id = c.application_id \
                 LEFT JOIN jobs j ON j.id = a.job_id LEFT JOIN messages m ON m.id = (SELECT id FROM messages \
                 WHERE conversation_id = c.id ORDER BY ts DESC LIMIT 1) \
                 WHERE c.state IN ('draft_ready', 'approved', 'waiting', 'triaged', 'new') \
                 ORDER BY c.state IN ('draft_ready', 'triaged', 'new') DESC, c.updated_at DESC LIMIT 40",
            )?;
            let rows = q.query_map([], Talk::read)?;
            Ok((
                rows.collect::<rusqlite::Result<Vec<_>>>()?,
                inbox::clean_approvals(conn)?,
            ))
        })?;
        if rows.is_empty() {
            return Ok("📭 Переписок, которые ждут чего-то, нет.".into());
        }
        let ago = |ts: &str| {
            hours_since(ts, self.clock.now()).map_or(String::new(), |h| match h {
                h if h < 1.0 => format!("{} мин", (h * 60.0) as i64),
                h if h < 48.0 => format!("{} ч", h as i64),
                h => format!("{} дн", (h / 24.0) as i64),
            })
        };
        let (mut need, mut news, mut wait) = (Vec::new(), Vec::<(String, usize)>::new(), Vec::new());
        for r in rows {
            let ago = ago(&r.updated_at);
            if !["draft_ready", "triaged", "new"].contains(&&*r.state) {
                wait.push(format!("• {} · {ago}", r.who));
            } else if r.bulk() {
                match news.iter_mut().find(|(who, _)| *who == r.who) {
                    Some((_, n)) => *n += 1,
                    None => news.push((r.who, 1)),
                }
            } else {
                let (rank, kind) = match &*r.category {
                    "invite" => (0, "🎯 Интервью/созвон"),
                    "info_request" => (1, "📝 Просят данные"),
                    "screening_question" => (2, "💬 Вопрос"),
                    _ => (2, "✉️ Письмо"),
                };
                let line = format!("{kind}: {}\n   «{}» · {ago} назад", r.who, head(&r.subject, 70));
                need.push((rank, line));
            }
        }
        let mut out = Vec::new();
        if !need.is_empty() {
            out.push(format!(
                "✍️ Ждут твоего ответа: {} (черновики в Gmail)",
                need.len()
            ));
            need.sort_by_key(|(rank, _)| *rank);
            out.extend(need.into_iter().map(|(_, line)| line));
        }
        if !news.is_empty() {
            news.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
            let names = news.into_iter().map(|(who, n)| match n {
                1 => who,
                n => format!("{who} ×{n}"),
            });
            let names: Vec<String> = names.collect();
            out.push(format!(
                "\n📰 Похоже на рассылки, отвечать не нужно: {}",
                names.join(", ")
            ));
        }
        if !wait.is_empty() {
            out.push(format!("\n⏳ Ждём ответа от них: {}", wait.len()));
            out.extend(wait.into_iter().take(8));
        }
        if total > 0 {
            out.push(format!(
                "\nЧерновики, отправленные без правок: {clean}/{total} (автоответы — после {})",
                cfg.policy.l2_min_clean_approvals
            ));
        }
        Ok(out.join("\n"))
    }
}

/// One conversation for /inbox, with its newest message.
struct Talk {
    state: String,
    updated_at: String,
    who: String,
    subject: String,
    category: String,
    from: String,
    links: Vec<Value>,
}

impl Talk {
    fn read(r: &Row) -> rusqlite::Result<Self> {
        let parsed =
            |raw: Option<String>| serde_json::from_str::<Value>(&raw.unwrap_or_default()).unwrap_or_default();
        let data = parsed(r.get(1)?);
        let said = |key: &str| data[key].as_str().filter(|v| !v.is_empty());
        let company: Option<String> = r.get(3)?;
        let who = match company.filter(|c| !c.is_empty()) {
            Some(company) => format!("{company} — {}", text(r, 4)?),
            None => said("name")
                .or_else(|| said("counterpart"))
                .unwrap_or("?")
                .to_owned(),
        };
        Ok(Self {
            state: r.get(0)?,
            updated_at: r.get(2)?,
            who,
            subject: said("subject").unwrap_or("").to_owned(),
            category: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
            from: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
            links: parsed(r.get(7)?)["links"].as_array().cloned().unwrap_or_default(),
        })
    }

    /// Looks like a newsletter. A person writing through LinkedIn is none, though the mail has unsubscribe links.
    fn bulk(&self) -> bool {
        static NEWS: LazyLock<PyRegex> = LazyLock::new(|| {
            let p = "unsubscribe|newsletter|/ads/|preferences|digest|weekly";
            PyRegex::new(p, true).expect("a valid pattern")
        });
        let links = self.links.iter().filter_map(Value::as_str);
        !self.from.ends_with("linkedin.com") && (links.chain([&*self.from])).any(|text| NEWS.is_match(text))
    }
}
