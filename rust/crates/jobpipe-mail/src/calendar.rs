//! Interview scheduling helpers (`services/calendar.py`, S7, ADR 0025). Read-only: nothing here books, accepts or
//! creates events. Reminders are in `jobpipe_services::remind`.
//!
//! * Busy times come from the calendar's secret iCal address (`CALENDAR_ICS_URL` in secrets.env), so no OAuth.
//! * Free slots are proposed in the owner's working hours and shown in the recruiter's time zone when the job's
//!   country gives one; the owner approves the draft that contains them.
//! * An invitation is read for its start, end, title and meeting link, so the interview is recorded and reminded of.
//!
//! The iCal parser is small on purpose: VEVENT with DTSTART and DTEND in UTC, with TZID, or all-day. Recurring events
//! count at their first occurrence only (listed in docs/TODO.md).

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use jiff::civil::{Date, DateTime, Time, Weekday};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ToSpan, ZonedDateTime};
use jobpipe_core::http::{Request, Transport};
use jobpipe_core::pystr::{self, PyRegex, splitlines, strip};
use jobpipe_core::{Error, Result};

/// One zone per country, for showing slots to the recruiter. Unknown: Almaty and UTC.
const COUNTRY_TZ: [(&str, &str); 28] = [
    ("DE", "Europe/Berlin"),
    ("NL", "Europe/Amsterdam"),
    ("GB", "Europe/London"),
    ("UK", "Europe/London"),
    ("IE", "Europe/Dublin"),
    ("FR", "Europe/Paris"),
    ("ES", "Europe/Madrid"),
    ("IT", "Europe/Rome"),
    ("PL", "Europe/Warsaw"),
    ("CH", "Europe/Zurich"),
    ("AT", "Europe/Vienna"),
    ("SE", "Europe/Stockholm"),
    ("CY", "Asia/Nicosia"),
    ("AE", "Asia/Dubai"),
    ("SG", "Asia/Singapore"),
    ("HK", "Asia/Hong_Kong"),
    ("US", "America/New_York"),
    ("CA", "America/Toronto"),
    ("KZ", "Asia/Almaty"),
    ("RU", "Europe/Moscow"),
    ("AM", "Asia/Yerevan"),
    ("GE", "Asia/Tbilisi"),
    ("RS", "Europe/Belgrade"),
    ("PT", "Europe/Lisbon"),
    ("CZ", "Europe/Prague"),
    ("IL", "Asia/Jerusalem"),
    ("JP", "Asia/Tokyo"),
    ("AU", "Australia/Sydney"),
];

fn rx(pattern: &str) -> PyRegex {
    PyRegex::new(pattern, true).expect("a fixed pattern")
}

static MEETING_LINK: LazyLock<PyRegex> = LazyLock::new(|| {
    rx(
        r"https?://(?:[\w-]+\.)?(?:zoom\.us|meet\.google\.com|teams\.microsoft\.com|teams\.live\.com|webex\.com|whereby\.com)/\S+",
    )
});
static BOOKING_LINK: LazyLock<PyRegex> = LazyLock::new(|| {
    rx(
        r"https?://(?:[\w-]+\.)?(?:calendly\.com|cal\.com|goodtime\.io|savvycal\.com|youcanbook\.me|hubspot\.com/meetings|zcal\.co)/\S+",
    )
});
static FOLD: LazyLock<PyRegex> = LazyLock::new(|| rx(r"\r?\n[ \t]"));
static TZID: LazyLock<PyRegex> =
    LazyLock::new(|| PyRegex::new("TZID=([^;:]+)", false).expect("a fixed pattern"));
/// `strptime("%Y%m%dT%H%M%S")`: Python also takes a single digit where two are usual ("T1000" is 10:00:00).
static STAMP: LazyLock<PyRegex> = LazyLock::new(|| {
    rx(
        r"\A([0-9]{4})(1[0-2]|0[1-9]|[1-9])(3[01]|[12][0-9]|0[1-9]|[1-9]| [1-9])T(2[0-3]|[01][0-9]|[0-9])([0-5][0-9]|[0-9])(6[01]|[0-5][0-9]|[0-9])",
    )
});

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub start: Timestamp,
    pub end: Timestamp,
    pub summary: String,
    pub location: String,
    /// The link of the video meeting.
    pub url: String,
    pub uid: String,
}

/// The time zone the recruiter of a company in this country (two letters) most likely lives in.
pub fn country_tz(country: Option<&str>) -> Option<&'static str> {
    let country = country?.to_uppercase();
    COUNTRY_TZ.iter().find(|(c, _)| *c == country).map(|(_, tz)| *tz)
}

fn bad(what: &str) -> Error {
    Error::Invalid(format!("not a calendar date: {what:?}"))
}

fn zone(name: &str) -> Result<TimeZone> {
    TimeZone::get(name).map_err(|_| Error::Config(format!("unknown time zone {name:?}")))
}

/// The zone an event names, None when there is no such zone.
fn event_zone(name: &str) -> Result<Option<TimeZone>> {
    let odd = |part: &str| matches!(part, "" | "." | "..");
    if name.split('/').any(odd) || name.contains('\0') {
        return Err(bad(name)); // Python refuses it, because zones are files there
    }
    // names are exact in Python
    Ok(TimeZone::get(name).ok().filter(|tz| tz.iana_name() == Some(name)))
}

/// A wall clock time in a zone. When the clock jumps, both languages take the offset from before the jump.
fn moment(at: DateTime, tz: TimeZone) -> Result<Timestamp> {
    let t = match at.to_zoned_datetime(tz) {
        Ok(t) => t.timestamp(),
        Err(_) if at.year() == 9999 => Timestamp::MAX, // "for ever"; jiff ends a day before Python
        Err(_) => return Err(bad(&at.to_string())),
    };
    let year = t.to_zoned_datetime(TimeZone::UTC).year();
    if (1..=9999).contains(&year) {
        Ok(t)
    } else {
        Err(bad(&at.to_string()))
    }
}

fn stamp(value: &str, end: &str) -> Result<DateTime> {
    let read = || {
        let groups = STAMP.captures_iter(value).next()?;
        let whole = groups.first().copied().flatten()?;
        if &value[whole.1..] != end {
            return None;
        }
        let part = |i: usize| {
            groups
                .get(i)
                .copied()
                .flatten()
                .map(|(a, b)| value[a..b].trim_start())
        };
        let small = |i: usize| part(i)?.parse::<i8>().ok();
        let day = Date::new(part(1)?.parse().ok().filter(|y| *y > 0)?, small(2)?, small(3)?).ok()?;
        Some(DateTime::from_parts(
            day,
            Time::new(small(4)?, small(5)?, small(6)?, 0).ok()?,
        ))
    };
    read().ok_or_else(|| bad(value))
}

fn date_time(value: &str, params: &str, default_tz: &str) -> Result<Timestamp> {
    if value.len() == 8 && value.bytes().all(|b| b.is_ascii_digit()) {
        let midnight = stamp(&format!("{value}T000000"), "")?; // all-day
        return moment(midnight, zone(default_tz)?);
    }
    if value.ends_with('Z') {
        return moment(stamp(value, "Z")?, TimeZone::UTC);
    }
    let named = match TZID.first_groups(params).next() {
        Some(name) => event_zone(name.trim_matches('"'))?,
        None => None,
    };
    let tz = named.map_or_else(|| zone(default_tz), Ok)?;
    moment(stamp(pystr::head(value, 15), "")?, tz)
}

fn text(v: &str) -> String {
    let v = v
        .replace("\\n", "\n")
        .replace("\\,", ",")
        .replace("\\;", ";")
        .replace("\\\\", "\\");
    strip(&v).to_owned()
}

/// The events of a calendar, without the cancelled ones. A date that makes no sense is an error for all of them.
pub fn parse_ics(ics: &str, default_tz: &str) -> Result<Vec<Event>> {
    let mut events = Vec::new();
    let unfolded = FOLD.replace(ics, "");
    // name -> value and parameters, of the event that is open
    let mut open: Option<HashMap<&str, (&str, &str)>> = None;
    for line in splitlines(&unfolded) {
        if line == "BEGIN:VEVENT" {
            open = Some(HashMap::new());
            continue;
        }
        let Some(fields) = &mut open else { continue };
        if line == "END:VEVENT" {
            events.extend(event(fields, default_tz)?);
            open = None;
        } else if let Some((head, value)) = line.split_once(':') {
            let (name, params) = head.split_once(';').unwrap_or((head, ""));
            match name {
                "DTSTART" | "DTEND" => fields.insert(name, (strip(value), params)),
                "SUMMARY" | "LOCATION" | "DESCRIPTION" | "UID" | "STATUS" => {
                    fields.insert(name, (value, params))
                }
                _ => None,
            };
        }
    }
    Ok(events)
}

fn event(fields: &HashMap<&str, (&str, &str)>, default_tz: &str) -> Result<Option<Event>> {
    let get = |name: &str| fields.get(name).map_or("", |(v, _)| *v);
    let Some((start, params)) = fields.get("DTSTART") else {
        return Ok(None);
    };
    if get("STATUS").to_uppercase() == "CANCELLED" {
        return Ok(None);
    }
    let start = date_time(start, params, default_tz)?;
    let end = match fields.get("DTEND") {
        Some((end, params)) => date_time(end, params, default_tz)?,
        None => start
            .checked_add(SignedDuration::from_hours(1))
            .map_err(|_| bad("an endless event"))?,
    };
    let location = text(get("LOCATION"));
    let link = |s: &str| MEETING_LINK.find(s).map(|(a, b)| s[a..b].to_owned());
    Ok(Some(Event {
        start,
        end,
        summary: text(get("SUMMARY")),
        url: link(&location)
            .or_else(|| link(&text(get("DESCRIPTION"))))
            .unwrap_or_default(),
        location,
        uid: get("UID").to_owned(),
    }))
}

/// When interviews may be proposed.
#[derive(Debug, Clone)]
pub struct SlotRules {
    /// Working days looked at (and up to nine more).
    pub days: usize,
    pub start_hour: i8,
    pub end_hour: i8,
    pub length_min: i64,
    pub count: usize,
    /// Hours from now to the first one.
    pub lead_hours: i64,
}

impl Default for SlotRules {
    fn default() -> Self {
        Self {
            days: 5,
            start_hour: 10,
            end_hour: 19,
            length_min: 60,
            count: 3,
            lead_hours: 18,
        }
    }
}

/// Free slots on working days, at most one per day. With `their_tz`, hours that are 09:00-18:00 for the recruiter come
/// first (10:00 in Almaty is 06:00 in Berlin); a day without such an hour gives the owner's first free hour.
pub fn free_slots(
    busy: &[Event],
    now: Timestamp,
    tz: &str,
    their_tz: Option<&str>,
    rules: &SlotRules,
) -> Result<Vec<Timestamp>> {
    let own = zone(tz)?;
    let theirs = their_tz
        .filter(|t| !t.is_empty() && *t != tz)
        .map(zone)
        .transpose()?;
    let length = SignedDuration::from_mins(rules.length_min);
    let earliest = now + SignedDuration::from_hours(rules.lead_hours);
    let mut day = now.to_zoned_datetime(own.clone()).date();
    let (mut out, mut checked) = (Vec::new(), 0);
    while out.len() < rules.count && checked < rules.days + 9 {
        day = day.checked_add(1.day()).map_err(|_| bad("the end of time"))?;
        if matches!(day.weekday(), Weekday::Saturday | Weekday::Sunday) {
            continue;
        }
        checked += 1;
        let at = |hour| moment(day.at(hour, 0, 0, 0), own.clone());
        let evening = at(rules.end_hour)?;
        let mut free = Vec::new();
        for hour in rules.start_hour..rules.end_hour {
            let (start, end) = (at(hour)?, at(hour)? + length);
            if start >= earliest && end <= evening && busy.iter().all(|b| end <= b.start || start >= b.end) {
                free.push(start);
            }
        }
        let good = free.iter().find(|s| {
            theirs.as_ref().is_some_and(|z| {
                let hour = |t: Timestamp| t.to_zoned_datetime(z.clone()).hour();
                hour(**s) >= 9 && hour(**s + length) <= 18
            })
        });
        out.extend(good.or(free.first()).copied());
    }
    Ok(out)
}

/// "Tue 08 Dec 10:00 (Berlin) / 14:00–15:00 Almaty"
pub fn format_slots(
    slots: &[Timestamp],
    own_tz: &str,
    their_country: Option<&str>,
    lang: &str,
    length_min: i64,
) -> Result<Vec<String>> {
    let own = zone(own_tz)?;
    let their = country_tz(their_country).filter(|t| *t != own_tz);
    let city = if lang == "ru" { "Алматы" } else { "Almaty" };
    let line = |s: &Timestamp| {
        let mine: ZonedDateTime = s.to_zoned_datetime(own.clone());
        let end = mine.datetime() + SignedDuration::from_mins(length_min);
        let hours = format!("{}–{} {city}", mine.strftime("%H:%M"), end.strftime("%H:%M"));
        if let Some(their) = their {
            let t = s
                .to_zoned_datetime(zone(their)?)
                .strftime("%a %d %b %H:%M")
                .to_string();
            let place = their.rsplit('/').next().unwrap_or(their).replace('_', " ");
            return Ok(format!("{t} ({place}) / {hours}"));
        }
        let offset = mine.offset().seconds().div_euclid(60);
        let sign = if offset < 0 { '-' } else { '+' };
        let mut utc = format!("UTC{sign}{:02}", offset.abs() / 60);
        if offset % 60 != 0 {
            utc += &format!(":{:02}", offset.abs() % 60);
        }
        Ok(format!("{} {hours} ({utc})", mine.strftime("%a %d %b")))
    };
    slots.iter().map(line).collect()
}

/// Links to a page where the recruiter lets one pick a time.
pub fn booking_links(text: &str, links: &[(String, String)]) -> Vec<String> {
    let in_text = BOOKING_LINK
        .find_iter(text)
        .map(|(a, b)| text[a..b].trim_end_matches(['.', ',', ')']));
    let in_links = links.iter().map(|(href, _)| href.as_str());
    let in_links = in_links.filter(|h| BOOKING_LINK.find(h).is_some_and(|(at, _)| at == 0));
    let mut out: Vec<String> = Vec::new();
    for link in in_text.chain(in_links) {
        if !out.iter().any(|o| o == link) {
            out.push(link.to_owned());
        }
    }
    out
}

// --- the owner's busy times ---------------------------------------------------------------------------------------

/// How long a loaded calendar is used.
const FRESH: Duration = Duration::from_secs(600);
const TIMEOUT: Duration = Duration::from_secs(20);
/// Calendars are far smaller. A longer one would be cut, and times that were cut off would look free.
const MAX_CALENDAR: u64 = 16 * 1024 * 1024;

/// The calendar behind the secret iCal address.
pub struct BusyCalendar<'a> {
    transport: &'a dyn Transport,
    cache: RefCell<HashMap<String, (Instant, Vec<Event>)>>,
}

impl<'a> BusyCalendar<'a> {
    pub fn new(transport: &'a dyn Transport) -> Self {
        Self {
            transport,
            cache: RefCell::default(),
        }
    }

    /// None when there is no address or the calendar cannot be read: then the draft keeps its placeholder, because
    /// times that were not checked are never proposed.
    pub fn load(&self, url: Option<&str>, tz: &str) -> Result<Option<Vec<Event>>> {
        let Some(url) = url.filter(|u| !u.is_empty()) else {
            return Ok(None);
        };
        if let Some((at, events)) = self.cache.borrow().get(url)
            && at.elapsed() < FRESH
        {
            return Ok(Some(events.clone()));
        }
        let answer = self.transport.send(&Request {
            url,
            body: None,
            headers: &[],
            timeout: TIMEOUT,
            follow_redirects: true,
        });
        let Some(mut answer) = answer.ok().filter(|a| (200..300).contains(&a.status)) else {
            return Ok(None);
        };
        let Some(ics) = answer
            .text(MAX_CALENDAR)
            .ok()
            .filter(|t| (t.len() as u64) < MAX_CALENDAR)
        else {
            return Ok(None);
        };
        let events = parse_ics(&ics, tz)?;
        self.cache
            .borrow_mut()
            .insert(url.to_owned(), (Instant::now(), events.clone()));
        Ok(Some(events))
    }

    /// Free slots as lines for a draft; None when they are not known or there are none.
    pub fn slot_lines(
        &self,
        url: Option<&str>,
        now: Timestamp,
        tz: &str,
        country: Option<&str>,
        lang: &str,
    ) -> Result<Option<Vec<String>>> {
        let Some(busy) = self.load(url, tz)? else {
            return Ok(None);
        };
        let rules = SlotRules::default();
        let slots = free_slots(&busy, now, tz, country_tz(country), &rules)?;
        let lines = format_slots(&slots, tz, country, lang, rules.length_min)?;
        Ok(Some(lines).filter(|l| !l.is_empty()))
    }
}
