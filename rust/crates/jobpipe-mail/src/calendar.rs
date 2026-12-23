//! Interview scheduling helpers (`services/calendar.py`, S7, ADR 0025). Read-only: nothing here books, accepts or
//! creates events. Reminders are in `jobpipe_services::remind`.
//!
//! * Busy times come from the calendar's secret iCal address (`CALENDAR_ICS_URL` in secrets.env), so no OAuth.
//! * Free slots are proposed in the owner's working hours and shown in the recruiter's time zone when the job's
//!   country gives one; the owner approves the draft that contains them.
//! * An invitation is read for its start, end, title and meeting link, so the interview is recorded and reminded of.
//!
//! The iCal parser is small on purpose: VEVENT with DTSTART and DTEND in UTC, with TZID, or all-day. A recurring event
//! counts every time it happens; a rule this module does not know counts at its first occurrence only.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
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

/// Outlook writes its own names for time zones (CLDR windowsZones). An unknown one means the owner's zone.
const OUTLOOK_ZONES: [(&str, &str); 33] = [
    ("UTC", "UTC"),
    ("GMT Standard Time", "Europe/London"),
    ("Greenwich Standard Time", "Atlantic/Reykjavik"),
    ("W. Europe Standard Time", "Europe/Berlin"),
    ("Romance Standard Time", "Europe/Paris"),
    ("Central Europe Standard Time", "Europe/Budapest"),
    ("Central European Standard Time", "Europe/Warsaw"),
    ("GTB Standard Time", "Europe/Bucharest"),
    ("FLE Standard Time", "Europe/Kiev"),
    ("E. Europe Standard Time", "Europe/Chisinau"),
    ("Turkey Standard Time", "Europe/Istanbul"),
    ("Israel Standard Time", "Asia/Jerusalem"),
    ("Russian Standard Time", "Europe/Moscow"),
    ("Arab Standard Time", "Asia/Riyadh"),
    ("Arabian Standard Time", "Asia/Dubai"),
    ("Georgian Standard Time", "Asia/Tbilisi"),
    ("Caucasus Standard Time", "Asia/Yerevan"),
    ("Ekaterinburg Standard Time", "Asia/Yekaterinburg"),
    ("West Asia Standard Time", "Asia/Tashkent"),
    ("Qyzylorda Standard Time", "Asia/Qyzylorda"),
    ("Central Asia Standard Time", "Asia/Bishkek"),
    ("India Standard Time", "Asia/Kolkata"),
    ("N. Central Asia Standard Time", "Asia/Novosibirsk"),
    ("China Standard Time", "Asia/Shanghai"),
    ("Singapore Standard Time", "Asia/Singapore"),
    ("Tokyo Standard Time", "Asia/Tokyo"),
    ("Korea Standard Time", "Asia/Seoul"),
    ("AUS Eastern Standard Time", "Australia/Sydney"),
    ("Eastern Standard Time", "America/New_York"),
    ("Central Standard Time", "America/Chicago"),
    ("Mountain Standard Time", "America/Denver"),
    ("Pacific Standard Time", "America/Los_Angeles"),
    ("E. South America Standard Time", "America/Sao_Paulo"),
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
    LazyLock::new(|| PyRegex::new(r#"TZID=("[^"]+"|[^;:]+)"#, false).expect("a fixed pattern"));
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

/// The zone a calendar names: "Europe/Berlin", Outlook's "W. Europe Standard Time", "/example.org/Europe/Berlin".
fn event_zone(name: &str) -> Option<TimeZone> {
    let outlook = OUTLOOK_ZONES.iter().find(|(o, _)| *o == name).map(|(_, z)| *z);
    let tail = name
        .rmatch_indices('/')
        .nth(1)
        .map_or(name, |(at, _)| &name[at + 1..]);
    let odd = |part: &str| matches!(part, "" | "." | "..");
    [outlook, Some(name), Some(tail)]
        .into_iter()
        .flatten()
        .filter(|n| !n.split('/').any(odd) && !n.contains('\0'))
        .find_map(|n| TimeZone::get(n).ok().filter(|tz| tz.iana_name() == Some(n))) // names are exact in Python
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

/// A date as it is written: on the clock of its own zone, where a repeating rule counts days.
fn own(value: &str, params: &str, default: &TimeZone) -> Result<(DateTime, TimeZone)> {
    if value.len() == 8 && value.bytes().all(|b| b.is_ascii_digit()) {
        return Ok((stamp(&format!("{value}T000000"), "")?, default.clone())); // all-day
    }
    if value.ends_with('Z') {
        return Ok((stamp(value, "Z")?, TimeZone::UTC));
    }
    let named = TZID.first_groups(params).next();
    let tz = named.and_then(|name| event_zone(name.trim_matches('"')));
    Ok((
        stamp(pystr::head(value, 15), "")?,
        tz.unwrap_or_else(|| default.clone()),
    ))
}

fn date_time(value: &str, params: &str, default: &TimeZone) -> Result<Timestamp> {
    let (at, tz) = own(value, params, default)?;
    moment(at, tz)
}

fn text(v: &str) -> String {
    let v = v
        .replace("\\n", "\n")
        .replace("\\,", ",")
        .replace("\\;", ";")
        .replace("\\\\", "\\");
    strip(&v).to_owned()
}

/// A VEVENT with what repeats it.
struct Raw {
    event: Event,
    begins: (DateTime, TimeZone),
    rule: String,
    /// EXDATE
    skipped: Vec<Timestamp>,
    /// RECURRENCE-ID: this one replaces that occurrence.
    moved: Option<Timestamp>,
    /// Kept only for the occurrence it takes away.
    cancelled: bool,
}

/// The lines of the VEVENT that is open: a value and its parameters.
#[derive(Default)]
struct Fields<'a> {
    one: HashMap<&'a str, (&'a str, &'a str)>,
    skipped: Vec<(&'a str, &'a str)>,
}

/// The events of a calendar, without the cancelled ones, a recurring one once. A date that makes no sense is an error
/// for all of them.
pub fn parse_ics(ics: &str, default_tz: &str) -> Result<Vec<Event>> {
    let raws = read(ics, default_tz)?.into_iter();
    Ok(raws.filter(|r| !r.cancelled).map(|r| r.event).collect())
}

fn read(ics: &str, default_tz: &str) -> Result<Vec<Raw>> {
    let default = zone(default_tz)?;
    let mut events = Vec::new();
    let unfolded = FOLD.replace(ics, "");
    let mut open: Option<Fields> = None;
    for line in splitlines(&unfolded) {
        if line == "BEGIN:VEVENT" {
            open = Some(Fields::default());
            continue;
        }
        let Some(fields) = &mut open else { continue };
        if line == "END:VEVENT" {
            events.extend(event(fields, &default)?);
            open = None;
        } else if let Some((head, value)) = line.split_once(':') {
            let (name, params) = head.split_once(';').unwrap_or((head, ""));
            match name {
                "EXDATE" => {
                    let days = value.split(',').map(strip).filter(|v| !v.is_empty());
                    fields.skipped.extend(days.map(|v| (v, params)));
                }
                "DTSTART" | "DTEND" | "RRULE" | "RECURRENCE-ID" => {
                    fields.one.insert(name, (strip(value), params));
                }
                "SUMMARY" | "LOCATION" | "DESCRIPTION" | "UID" | "STATUS" => {
                    fields.one.insert(name, (value, params));
                }
                _ => {}
            }
        }
    }
    Ok(events)
}

fn event(fields: &Fields, default: &TimeZone) -> Result<Option<Raw>> {
    let get = |name: &str| fields.one.get(name).map_or("", |(v, _)| *v);
    let Some((start, params)) = fields.one.get("DTSTART") else {
        return Ok(None);
    };
    let cancelled = get("STATUS").to_uppercase() == "CANCELLED";
    if cancelled && !fields.one.contains_key("RECURRENCE-ID") {
        return Ok(None);
    }
    let begins = own(start, params, default)?;
    let start = moment(begins.0, begins.1.clone())?;
    let end = match fields.one.get("DTEND") {
        Some((end, params)) => date_time(end, params, default)?,
        None => start
            .checked_add(SignedDuration::from_hours(1))
            .map_err(|_| bad("an endless event"))?,
    };
    let location = text(get("LOCATION"));
    let link = |s: &str| MEETING_LINK.find(s).map(|(a, b)| s[a..b].to_owned());
    let event = Event {
        start,
        end,
        summary: text(get("SUMMARY")),
        url: link(&location)
            .or_else(|| link(&text(get("DESCRIPTION"))))
            .unwrap_or_default(),
        location,
        uid: get("UID").to_owned(),
    };
    let day = |(value, params): &(&str, &str)| date_time(value, params, default);
    Ok(Some(Raw {
        event,
        begins,
        rule: get("RRULE").to_owned(),
        skipped: fields.skipped.iter().map(day).collect::<Result<_>>()?,
        moved: fields.one.get("RECURRENCE-ID").map(day).transpose()?,
        cancelled,
    }))
}

// --- recurring events (RFC 5545, the rules calendars write) ----------------------------------------------------------

const DAYS: [&str; 7] = ["MO", "TU", "WE", "TH", "FR", "SA", "SU"];
const RULE_PARTS: [&str; 8] = [
    "FREQ",
    "INTERVAL",
    "COUNT",
    "UNTIL",
    "BYDAY",
    "BYMONTHDAY",
    "BYMONTH",
    "WKST",
];
/// A rule is followed this long from its first day.
const MAX_YEARS: i32 = 20;
static BY_DAY: LazyLock<PyRegex> = LazyLock::new(|| {
    PyRegex::new(r"\A([+-]?[0-9]+)?(MO|TU|WE|TH|FR|SA|SU)\z", false).expect("a fixed pattern")
});

#[derive(Clone, Copy)]
enum Freq {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

/// The days a rule falls on.
struct Rule {
    freq: Freq,
    every: i64,
    /// Which one of the month (from its end when negative) and the weekday from Monday.
    by_day: Vec<(Option<i64>, i8)>,
    by_date: Vec<i64>,
    first: Date,
}

fn days_between(from: Date, to: Date) -> i64 {
    i64::from((to - from).get_days())
}

impl Rule {
    /// None for a rule this module does not know.
    fn new(parts: &HashMap<&str, &str>, first: Date) -> Option<Self> {
        let list = |name| {
            let all: &str = parts.get(name).copied().unwrap_or_default();
            all.split(',').filter(|d| !d.is_empty())
        };
        let every = parts.get("INTERVAL").map_or(Some(1), |n| strip(n).parse().ok())?;
        let by_day = |d: &str| {
            let groups = BY_DAY.captures_iter(d).next()?;
            let part = |i: usize| groups.get(i).copied().flatten().map(|(a, b)| &d[a..b]);
            let weekday = DAYS.iter().position(|name| Some(*name) == part(2))?;
            Some((
                part(1)
                    .map(|n| n.parse().ok())
                    .map_or(Some(None), |n| n.map(Some))?,
                weekday as i8,
            ))
        };
        let by_day: Vec<(Option<i64>, i8)> = list("BYDAY").map(by_day).collect::<Option<_>>()?;
        let by_date: Vec<i64> = list("BYMONTHDAY")
            .map(|d| strip(d).parse().ok())
            .collect::<Option<_>>()?;
        let freq = match *parts.get("FREQ")? {
            "DAILY" => Freq::Daily,
            "WEEKLY" => Freq::Weekly,
            "MONTHLY" => Freq::Monthly,
            "YEARLY" => Freq::Yearly,
            _ => return None,
        };
        let monthly = matches!(freq, Freq::Monthly);
        let yearly = matches!(freq, Freq::Yearly);
        let unknown = parts.keys().any(|k| !RULE_PARTS.contains(k))
            || every < 1
            || parts.get("WKST").is_some_and(|d| *d != "MO")
            || (!by_day.is_empty() && !by_date.is_empty())
            || (!monthly && (!by_date.is_empty() || by_day.iter().any(|(nth, _)| nth.is_some())))
            || (yearly && !by_day.is_empty())
            || parts
                .get("BYMONTH")
                .is_some_and(|m| !yearly || *m != first.month().to_string());
        (!unknown).then_some(Self {
            freq,
            every,
            by_day,
            by_date,
            first,
        })
    }

    fn fits(&self, d: Date) -> bool {
        let weekday = d.weekday().to_monday_zero_offset();
        let on_weekday = || self.by_day.iter().any(|(_, w)| *w == weekday);
        let first = self.first;
        match self.freq {
            Freq::Daily => {
                days_between(first, d) % self.every == 0 && (self.by_day.is_empty() || on_weekday())
            }
            Freq::Weekly => {
                let offset = i64::from(first.weekday().to_monday_zero_offset());
                let same_day = if self.by_day.is_empty() {
                    d.weekday() == first.weekday()
                } else {
                    on_weekday()
                };
                (days_between(first, d) + offset) / 7 % self.every == 0 && same_day
            }
            Freq::Monthly => {
                let months = (i64::from(d.year()) - i64::from(first.year())) * 12 + i64::from(d.month())
                    - i64::from(first.month());
                months % self.every == 0 && self.in_month(d, weekday)
            }
            Freq::Yearly => {
                (i64::from(d.year()) - i64::from(first.year())) % self.every == 0
                    && (d.month(), d.day()) == (first.month(), first.day())
            }
        }
    }

    fn in_month(&self, d: Date, weekday: i8) -> bool {
        let (day, last) = (i64::from(d.day()), i64::from(d.days_in_month()));
        if !self.by_date.is_empty() {
            return self.by_date.iter().any(|n| *n == day || *n == day - last - 1);
        }
        if self.by_day.is_empty() {
            return d.day() == self.first.day();
        }
        let (nth, from_end) = ((day - 1) / 7 + 1, -((last - day) / 7 + 1));
        let fits = |n: &Option<i64>| n.is_none_or(|n| n == nth || n == from_end);
        self.by_day.iter().any(|(n, w)| *w == weekday && fits(n))
    }
}

/// The rule of an event, how many times it happens and when it ends. None when it is not understood.
fn rule_of(raw: &Raw) -> Option<(Rule, Option<i64>, Option<Timestamp>)> {
    let text = raw.rule.to_uppercase();
    let parts = text
        .split(';')
        .filter(|p| !p.is_empty())
        .map(|p| p.split_once('='));
    let parts: HashMap<&str, &str> = parts.collect::<Option<_>>()?;
    let count: i64 = parts.get("COUNT").map_or(Some(0), |n| strip(n).parse().ok())?;
    let rule = Rule::new(&parts, raw.begins.0.date())?;
    let mut stop = parts.get("UNTIL").map(|t| date_time(t, "", &raw.begins.1).ok());
    if parts.get("UNTIL").is_some_and(|t| !t.contains('T')) {
        let a_day = SignedDuration::from_hours(24) - SignedDuration::from_secs(1); // the whole of it
        stop = stop.map(|t| t?.saturating_add(a_day).ok());
    }
    let stop = match stop {
        Some(t) => Some(t?),
        None => None,
    };
    Some((rule, Some(count).filter(|n| *n != 0), stop))
}

/// The starts of a recurring event that touch [since, until].
fn occurrences(raw: &Raw, since: Timestamp, until: Timestamp) -> Result<Vec<Timestamp>> {
    let Some((rule, mut left, stop)) = rule_of(raw) else {
        return Ok(vec![raw.event.start]);
    };
    let length = raw.event.end.duration_since(raw.event.start);
    let (first, zone) = (raw.begins.0.date(), &raw.begins.1);
    let (mut out, mut day) = (Vec::new(), first);
    for _ in 0..=MAX_YEARS * 366 {
        // the first day counts whether the rule falls on it or not (RFC 5545)
        if day == first || rule.fits(day) {
            let start = moment(day.to_datetime(raw.begins.0.time()), zone.clone())?;
            if start > until || stop.is_some_and(|s| start > s) {
                break;
            }
            if start.duration_since(since) >= -length {
                out.push(start);
            }
            left = left.map(|n| n - 1);
            if left == Some(0) {
                break;
            }
        }
        day = day.checked_add(1.day()).map_err(|_| bad("the end of time"))?;
    }
    Ok(out)
}

/// Every event of a calendar as it happens: a recurring one as many times as it falls between the two moments.
pub fn busy_times(ics: &str, tz: &str, since: Timestamp, until: Timestamp) -> Result<Vec<Event>> {
    let raws = read(ics, tz)?;
    let moved: HashSet<(&str, Timestamp)> = raws
        .iter()
        .filter_map(|r| Some((r.event.uid.as_str(), r.moved?)))
        .collect();
    let mut out = Vec::new();
    for r in raws.iter().filter(|r| !r.cancelled) {
        if r.rule.is_empty() || r.moved.is_some() {
            out.push(r.event.clone());
            continue;
        }
        let length = r.event.end.duration_since(r.event.start);
        for start in occurrences(r, since, until)? {
            if r.skipped.contains(&start) || moved.contains(&(r.event.uid.as_str(), start)) {
                continue;
            }
            let end = start.checked_add(length).map_err(|_| bad("an endless event"))?;
            out.push(Event {
                start,
                end,
                ..r.event.clone()
            });
        }
    }
    Ok(out)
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
/// Days ahead a calendar is read for: slots are looked for at most 14 working days ahead.
const BUSY_DAYS: i64 = 40;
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
    pub fn load(&self, url: Option<&str>, tz: &str, now: Timestamp) -> Result<Option<Vec<Event>>> {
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
        let day = |n| SignedDuration::from_hours(24 * n);
        let events = busy_times(&ics, tz, now - day(1), now + day(BUSY_DAYS))?;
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
        let Some(busy) = self.load(url, tz, now)? else {
            return Ok(None);
        };
        let rules = SlotRules::default();
        let slots = free_slots(&busy, now, tz, country_tz(country), &rules)?;
        let lines = format_slots(&slots, tz, country, lang, rules.length_min)?;
        Ok(Some(lines).filter(|l| !l.is_empty()))
    }
}
