"""Interview scheduling helpers (S7, ADR 0025). Read-only: nothing here books, accepts or creates events.

* busy times come from the calendar's secret iCal address (`CALENDAR_ICS_URL` in secrets.env;
  Google Calendar -> Settings -> "Secret address in iCal format"), so no OAuth is needed;
* free slots are proposed in the owner's working hours and shown in the recruiter's time zone
  when the job's country gives one; the owner approves the draft that contains them;
* an invitation (a text/calendar part or an .ics attachment) is parsed for its start, end, title
  and meeting link, so the interview can be recorded and reminded.

The iCal parser is deliberately small: VEVENT DTSTART/DTEND in UTC, with TZID, or all-day.
`busy_times` repeats recurring events (RRULE by day, week, month or year, with EXDATE and moved occurrences); a rule
it does not know keeps its first occurrence only. An invitation (`parse_ics`) is always taken at its first one.
"""
from __future__ import annotations

import contextlib
import re
from dataclasses import dataclass, field, replace
from datetime import UTC, date, datetime, time, timedelta
from zoneinfo import ZoneInfo, ZoneInfoNotFoundError

# One representative zone per country, for showing slots to the recruiter. Unknown: Almaty + UTC.
COUNTRY_TZ = {"DE": "Europe/Berlin", "NL": "Europe/Amsterdam", "GB": "Europe/London", "UK": "Europe/London",
              "IE": "Europe/Dublin", "FR": "Europe/Paris", "ES": "Europe/Madrid", "IT": "Europe/Rome",
              "PL": "Europe/Warsaw", "CH": "Europe/Zurich", "AT": "Europe/Vienna", "SE": "Europe/Stockholm",
              "CY": "Asia/Nicosia", "AE": "Asia/Dubai", "SG": "Asia/Singapore", "HK": "Asia/Hong_Kong",
              "US": "America/New_York", "CA": "America/Toronto", "KZ": "Asia/Almaty", "RU": "Europe/Moscow",
              "AM": "Asia/Yerevan", "GE": "Asia/Tbilisi", "RS": "Europe/Belgrade", "PT": "Europe/Lisbon",
              "CZ": "Europe/Prague", "IL": "Asia/Jerusalem", "JP": "Asia/Tokyo", "AU": "Australia/Sydney"}
MEETING_LINK = re.compile(r"https?://(?:[\w-]+\.)?(?:zoom\.us|meet\.google\.com|teams\.microsoft\.com|"
                          r"teams\.live\.com|webex\.com|whereby\.com)/\S+", re.I)
BOOKING_LINK = re.compile(r"https?://(?:[\w-]+\.)?(?:calendly\.com|cal\.com|goodtime\.io|savvycal\.com|"
                          r"youcanbook\.me|hubspot\.com/meetings|zcal\.co)/\S+", re.I)


@dataclass(frozen=True)
class Event:
    start: datetime          # aware, UTC
    end: datetime
    summary: str = ""
    location: str = ""
    url: str = ""
    uid: str = ""


@dataclass(frozen=True)
class _Raw:
    """A VEVENT with what repeats it."""

    event: Event
    begins: datetime                                       # in its own time zone, where the rule counts days
    rule: str = ""
    skipped: frozenset[datetime] = field(default_factory=frozenset)      # EXDATE, UTC
    moved: datetime | None = None                          # RECURRENCE-ID: this one replaces that occurrence
    cancelled: bool = False                                # kept only for the occurrence it takes away


def _unfold(text: str) -> list[str]:
    return re.sub(r"\r?\n[ \t]", "", text).splitlines()


def _dt(value: str, params: str, default_tz: str) -> datetime:
    return _own(value, params, default_tz).astimezone(UTC)


def _own(value: str, params: str, default_tz: str) -> datetime:
    if re.fullmatch(r"\d{8}", value):                                  # all-day
        d = datetime.strptime(value, "%Y%m%d").date()
        return datetime.combine(d, time(0), ZoneInfo(default_tz))
    if value.endswith("Z"):
        return datetime.strptime(value, "%Y%m%dT%H%M%SZ").replace(tzinfo=UTC)
    m = re.search(r'TZID=("[^"]+"|[^;:]+)', params)
    tz = _named_zone(m.group(1).strip('"')) if m else None
    return datetime.strptime(value[:15], "%Y%m%dT%H%M%S").replace(tzinfo=tz or ZoneInfo(default_tz))


# Outlook writes its own names for time zones (CLDR windowsZones); an unknown one had meant the owner's zone, so an
# interview was announced hours off.
OUTLOOK_ZONES = {
    "UTC": "UTC", "GMT Standard Time": "Europe/London", "Greenwich Standard Time": "Atlantic/Reykjavik",
    "W. Europe Standard Time": "Europe/Berlin", "Romance Standard Time": "Europe/Paris",
    "Central Europe Standard Time": "Europe/Budapest", "Central European Standard Time": "Europe/Warsaw",
    "GTB Standard Time": "Europe/Bucharest", "FLE Standard Time": "Europe/Kiev",
    "E. Europe Standard Time": "Europe/Chisinau",
    "Turkey Standard Time": "Europe/Istanbul", "Israel Standard Time": "Asia/Jerusalem",
    "Russian Standard Time": "Europe/Moscow", "Arab Standard Time": "Asia/Riyadh",
    "Arabian Standard Time": "Asia/Dubai",
    "Georgian Standard Time": "Asia/Tbilisi", "Caucasus Standard Time": "Asia/Yerevan",
    "Ekaterinburg Standard Time": "Asia/Yekaterinburg", "West Asia Standard Time": "Asia/Tashkent",
    "Qyzylorda Standard Time": "Asia/Qyzylorda", "Central Asia Standard Time": "Asia/Bishkek",
    "India Standard Time": "Asia/Kolkata", "N. Central Asia Standard Time": "Asia/Novosibirsk",
    "China Standard Time": "Asia/Shanghai", "Singapore Standard Time": "Asia/Singapore",
    "Tokyo Standard Time": "Asia/Tokyo", "Korea Standard Time": "Asia/Seoul",
    "AUS Eastern Standard Time": "Australia/Sydney", "Eastern Standard Time": "America/New_York",
    "Central Standard Time": "America/Chicago", "Mountain Standard Time": "America/Denver",
    "Pacific Standard Time": "America/Los_Angeles", "E. South America Standard Time": "America/Sao_Paulo",
}


def _named_zone(name: str) -> ZoneInfo | None:
    """The zone a calendar names: "Europe/Berlin", Outlook's "W. Europe Standard Time", "/example.org/Europe/Berlin"."""
    tail = "/".join(name.split("/")[-2:])
    for known in (OUTLOOK_ZONES.get(name), name, tail):
        with contextlib.suppress(ZoneInfoNotFoundError, ValueError, OSError):
            if known:
                return ZoneInfo(known)
    return None


def _text(v: str) -> str:
    return v.replace("\\n", "\n").replace("\\,", ",").replace("\\;", ";").replace("\\\\", "\\").strip()


def parse_ics(text: str, default_tz: str = "Asia/Almaty") -> list[Event]:
    return [r.event for r in _read(text, default_tz) if not r.cancelled]


def _read(text: str, default_tz: str) -> list[_Raw]:
    events, cur = [], None
    for line in _unfold(text):
        if line == "BEGIN:VEVENT":
            cur = {"EXDATE": []}
        elif line == "END:VEVENT" and cur is not None:
            cancelled = cur.get("STATUS", ("", ""))[0].upper() == "CANCELLED"
            if "DTSTART" in cur and (not cancelled or "RECURRENCE-ID" in cur):
                start = _dt(*cur["DTSTART"], default_tz)
                end = _dt(*cur["DTEND"], default_tz) if "DTEND" in cur else start + timedelta(hours=1)
                desc = cur.get("DESCRIPTION", ("", ""))[0]
                loc = _text(cur.get("LOCATION", ("", ""))[0])
                link = (MEETING_LINK.search(loc) or MEETING_LINK.search(_text(desc)))
                event = Event(start, end, _text(cur.get("SUMMARY", ("", ""))[0]), loc,
                              link.group(0) if link else "", cur.get("UID", ("", ""))[0])
                events.append(_Raw(event, _own(*cur["DTSTART"], default_tz), cur.get("RRULE", ("", ""))[0],
                                   frozenset(_dt(v, p, default_tz) for v, p in cur["EXDATE"]),
                                   _dt(*cur["RECURRENCE-ID"], default_tz) if "RECURRENCE-ID" in cur else None,
                                   cancelled))
            cur = None
        elif cur is not None and ":" in line:
            head, value = line.split(":", 1)
            name, _, params = head.partition(";")
            if name == "EXDATE":
                cur[name] += [(v.strip(), params) for v in value.split(",") if v.strip()]
            elif name in ("DTSTART", "DTEND", "RRULE", "RECURRENCE-ID"):
                cur[name] = (value.strip(), params)
            elif name in ("SUMMARY", "LOCATION", "DESCRIPTION", "UID", "STATUS"):
                cur[name] = (value, params)
    return events


DAYS = ("MO", "TU", "WE", "TH", "FR", "SA", "SU")
RULE_PARTS = {"FREQ", "INTERVAL", "COUNT", "UNTIL", "BYDAY", "BYMONTHDAY", "BYMONTH", "WKST"}
MAX_YEARS = 20                       # a rule is followed this long from its first day


def _matcher(rule: dict[str, str], first: date):
    """A test «does the rule fall on this day», or None for a rule this module does not know."""
    freq, every = rule.get("FREQ"), int(rule.get("INTERVAL", "1"))
    by_day = [re.fullmatch(r"([+-]?\d+)?(MO|TU|WE|TH|FR|SA|SU)", d) for d in rule.get("BYDAY", "").split(",") if d]
    by_date = [int(d) for d in rule.get("BYMONTHDAY", "").split(",") if d]
    if (set(rule) - RULE_PARTS or every < 1 or None in by_day or rule.get("WKST", "MO") != "MO"
            or (by_day and by_date) or (freq != "MONTHLY" and (by_date or any(m.group(1) for m in by_day)))
            or (freq == "YEARLY" and by_day) or rule.get("BYMONTH", str(first.month)) != str(first.month)
            or ("BYMONTH" in rule and freq != "YEARLY")):
        return None
    weekdays = {DAYS.index(m.group(2)) for m in by_day}

    def in_month(d: date) -> bool:
        last = (d.replace(day=28) + timedelta(days=4)).replace(day=1) - timedelta(days=1)
        if by_date:
            return d.day in by_date or d.day - last.day - 1 in by_date
        if by_day:
            nth, from_end = (d.day - 1) // 7 + 1, -((last.day - d.day) // 7 + 1)
            return any(DAYS.index(m.group(2)) == d.weekday() and (not m.group(1) or int(m.group(1)) in (nth, from_end))
                       for m in by_day)
        return d.day == first.day

    if freq == "DAILY":
        return lambda d: (d - first).days % every == 0 and (not weekdays or d.weekday() in weekdays)
    if freq == "WEEKLY":
        monday = first - timedelta(days=first.weekday())
        return lambda d: (d - monday).days // 7 % every == 0 and d.weekday() in (weekdays or {first.weekday()})
    if freq == "MONTHLY":
        return lambda d: ((d.year - first.year) * 12 + d.month - first.month) % every == 0 and in_month(d)
    if freq == "YEARLY":
        return lambda d: (d.year - first.year) % every == 0 and (d.month, d.day) == (first.month, first.day)
    return None


def _occurrences(raw: _Raw, since: datetime, until: datetime) -> list[datetime]:
    """The starts (UTC) of a recurring event that touch [since, until]."""
    length, first, zone = raw.event.end - raw.event.start, raw.begins.date(), raw.begins.tzinfo
    try:
        rule = dict(part.split("=", 1) for part in raw.rule.upper().split(";") if part)
        left = int(rule.get("COUNT", "0")) or None
        fits = _matcher(rule, first)
        stop = _dt(rule["UNTIL"], "", str(zone)) if "UNTIL" in rule else None
        if stop and "T" not in rule["UNTIL"]:
            stop += timedelta(days=1, seconds=-1)            # a day: the whole of it
    except ValueError:
        fits = None
    if fits is None:
        return [raw.event.start]
    out, day = [], first
    while (day - first).days <= MAX_YEARS * 366:
        # the first day counts whether the rule falls on it or not (RFC 5545)
        if day == first or fits(day):
            start = datetime.combine(day, raw.begins.time(), zone).astimezone(UTC)
            if start > until or (stop and start > stop):
                break
            if start + length >= since:
                out.append(start)
            if left is not None:
                left -= 1
                if not left:
                    break
        day += timedelta(days=1)
    return out


def busy_times(text: str, tz: str, since: datetime, until: datetime) -> list[Event]:
    """Every event of a calendar as it happens: a recurring one as many times as it falls between the two moments."""
    raws = _read(text, tz)
    moved = {(r.event.uid, r.moved) for r in raws if r.moved}
    out = []
    for r in raws:
        if r.cancelled:
            continue
        if not r.rule or r.moved:
            out.append(r.event)
            continue
        length = r.event.end - r.event.start
        out += [replace(r.event, start=s, end=s + length) for s in _occurrences(r, since, until)
                if s not in r.skipped and (r.event.uid, s) not in moved]
    return out


def free_slots(busy: list[Event], now: datetime, *, tz: str = "Asia/Almaty", days: int = 5, start_h: int = 10,
               end_h: int = 19, length_min: int = 60, count: int = 3, lead_h: int = 18,
               their_tz: str | None = None) -> list[datetime]:
    """Up to `count` free slots on working days, at most one per day, not before now + lead_h.
    With `their_tz`, hours that fall in 09:00-18:00 for the recruiter come first (S7 review: 10:00 in
    Almaty is 06:00 in Berlin); a day with no such hour falls back to the owner's first free hour."""
    zone = ZoneInfo(tz)
    theirs = ZoneInfo(their_tz) if their_tz and their_tz != tz else None
    out: list[datetime] = []
    earliest = now + timedelta(hours=lead_h)
    day: date = now.astimezone(zone).date()
    checked = 0
    while len(out) < count and checked < days + 9:
        day += timedelta(days=1)
        if day.weekday() >= 5:
            continue
        checked += 1
        free = []
        for h in range(start_h, end_h):
            s = datetime.combine(day, time(h), zone).astimezone(UTC)
            e = s + timedelta(minutes=length_min)
            if s < earliest or e > datetime.combine(day, time(end_h), zone).astimezone(UTC):
                continue
            if all(e <= b.start or s >= b.end for b in busy):
                free.append(s)
        if free:
            good = [s for s in free if theirs and s.astimezone(theirs).hour >= 9
                    and (s + timedelta(minutes=length_min)).astimezone(theirs).hour <= 18]
            out.append((good or free)[0])
    return out


def format_slots(slots: list[datetime], *, own_tz: str, their_country: str | None, lang: str,
                 length_min: int = 60) -> list[str]:
    their = COUNTRY_TZ.get((their_country or "").upper())
    lines = []
    for s in slots:
        mine = s.astimezone(ZoneInfo(own_tz))
        end = mine + timedelta(minutes=length_min)
        own = f"{mine:%H:%M}–{end:%H:%M} {'Алматы' if lang == 'ru' else 'Almaty'}"
        if their and their != own_tz:
            t = s.astimezone(ZoneInfo(their))
            label = f"{t:%a %d %b %H:%M} ({their.split('/')[-1].replace('_', ' ')}) / {own}"
        else:
            off = int(mine.utcoffset().total_seconds() // 60)
            sign, off = ("+" if off >= 0 else "-"), abs(off)
            label = f"{mine:%a %d %b} {own} (UTC{sign}{off // 60:02d}" + (f":{off % 60:02d})" if off % 60 else ")")
        lines.append(label)
    return lines


def booking_links(text: str, links: list[tuple[str, str]] = ()) -> list[str]:
    found = [m.group(0).rstrip(".,)") for m in BOOKING_LINK.finditer(text or "")]
    found += [h for h, _ in links if BOOKING_LINK.match(h)]
    return list(dict.fromkeys(found))


# --- loading the owner's busy times ----------------------------------------------------------

TRANSPORT = None          # tests set an httpx.MockTransport here
_cache: dict[str, tuple[float, list[Event]]] = {}


BUSY_DAYS = 40                       # free_slots looks at most 14 working days ahead


def load_busy(url: str | None, tz: str, now: datetime, *, ttl_s: float = 600) -> list[Event] | None:
    """Busy events from the secret iCal address; None when not configured or not reachable
    (then the draft keeps its placeholder: never propose times we could not check)."""
    import time as _time

    import httpx

    if not url:
        return None
    hit = _cache.get(url)
    if hit and _time.monotonic() - hit[0] < ttl_s:
        return hit[1]
    try:
        with httpx.Client(timeout=20, transport=TRANSPORT, follow_redirects=True) as c:
            r = c.get(url)
            r.raise_for_status()
    except httpx.HTTPError:
        return None
    events = busy_times(r.text, tz, now - timedelta(days=1), now + timedelta(days=BUSY_DAYS))
    _cache[url] = (_time.monotonic(), events)
    return events


def slot_lines(url: str | None, now: datetime, *, tz: str, country: str | None, lang: str) -> list[str] | None:
    busy = load_busy(url, tz, now)
    if busy is None:
        return None
    slots = free_slots(busy, now, tz=tz, their_tz=COUNTRY_TZ.get((country or "").upper()))
    return format_slots(slots, own_tz=tz, their_country=country, lang=lang) or None
