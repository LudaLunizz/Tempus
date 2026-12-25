// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Read events from GNOME's Evolution Data Server calendar files.
//!
//! EDS stores local calendars as iCalendar (.ics) files; this module reads
//! them every 60 seconds so the Tempus calendar stays in sync with GNOME
//! Calendar (or anything else that writes through EDS).
//!
//! Times are shown in local time: UTC (`...Z`) and `TZID=` times are converted.
//! Repeating events (RRULE/RDATE/EXDATE) are expanded over a window around today,
//! moved or changed single occurrences (RECURRENCE-ID) replace the original one,
//! and cancelled events are left out.

#![forbid(unsafe_code)]

use chrono::{
    DateTime, Days, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc,
};
use eframe::egui::Color32;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct EdsEvent {
    pub summary: String,
    pub date: NaiveDate,
    /// "HH:MM" or empty for all-day events.
    pub time: String,
}

#[derive(Clone, Debug)]
pub struct EdsCalendar {
    pub name: String,
    pub color: Color32,
    pub events: Vec<EdsEvent>,
}

const DEFAULT_COLOR: Color32 = Color32::from_rgb(98, 160, 234);

/// Repeating events are expanded from this many days back ...
const WINDOW_BACK_DAYS: u64 = 400;
/// ... to this many days ahead (the year view shows next year too).
const WINDOW_AHEAD_DAYS: u64 = 800;
/// At most this many occurrences per repeating event (a daily event over the window).
const MAX_OCCURRENCES: u16 = 1300;
/// An event that spans days shows on each of them, up to this many (ten years: a
/// term, a long leave). A repeating one only on the days inside the window ...
const MAX_SPAN_DAYS: u64 = 3660;
/// ... and on at most this many days in all (a daily series of month-long events).
const MAX_SERIES_DAYS: usize = 20_000;

/// The events of each calendar as last read, by source folder name.
fn last_good() -> std::sync::MutexGuard<'static, HashMap<String, Vec<EdsEvent>>> {
    static LAST: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Vec<EdsEvent>>>> =
        std::sync::LazyLock::new(Default::default);
    LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Discover and read all enabled EDS calendars that have a local .ics file.
pub fn fetch_calendars() -> Result<Vec<EdsCalendar>, String> {
    let data_dir = dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from(".local/share"))
        .join("evolution/calendar");
    let cache_dir = dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from(".cache"))
        .join("evolution/calendar");
    let config_dir = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from(".config"))
        .join("evolution/sources");
    let today = Local::now().date_naive();

    let mut calendars = Vec::new();
    // the same source can have a folder in both places: show it once
    let mut seen = std::collections::HashSet::new();
    let mut unreadable: Vec<(String, String, Color32)> = Vec::new();
    for base in [&data_dir, &cache_dir] {
        // lint-allow(swallowed-error): a missing calendar folder simply holds no calendars
        let Ok(rd) = fs::read_dir(base) else { continue };
        for entry in rd.flatten() {
            let dir = entry.path();
            let stem = entry.file_name().to_string_lossy().into_owned();
            if stem == "trash" || !dir.is_dir() {
                continue;
            }
            let ics = dir.join("calendar.ics");
            if !ics.is_file() || seen.contains(&stem) {
                continue;
            }
            let Some((name, color)) = source_info(&config_dir, &stem) else {
                continue; // switched off in the calendar settings
            };
            // lossy: one bad byte (a Latin-1 import) must not drop the whole calendar
            match fs::read(&ics) {
                Ok(bytes) => {
                    // unfold on the bytes first: a fold may split a UTF-8 character
                    // (RFC 5545 3.1), and decoding before would turn both halves into U+FFFD
                    let raw = String::from_utf8_lossy(&unfold_bytes(&bytes)).into_owned();
                    let mut events = parse_ics(&raw, today);
                    events.sort_by(|a, b| (&a.date, &a.time).cmp(&(&b.date, &b.time)));
                    last_good().insert(stem.clone(), events.clone());
                    seen.insert(stem);
                    calendars.push(EdsCalendar { name, color, events });
                }
                Err(e) => {
                    eprintln!("tempus: {}: {e}", ics.display());
                    // Evolution rewrites the file now and then: for a minute the
                    // calendar would vanish from the dashboard. Show the last read.
                    if let Some(events) = last_good().get(&stem).cloned() {
                        seen.insert(stem);
                        calendars.push(EdsCalendar { name, color, events });
                    } else {
                        // nothing read before (the first look, or after a restart): said
                        // below, unless the same calendar's other folder reads fine
                        unreadable.push((stem, name, color));
                    }
                }
            }
        }
    }
    // a calendar that could not be read and has no last good copy stays in the legend, said
    // so, instead of missing from the dashboard as if it were switched off
    for (stem, name, color) in unreadable {
        if seen.insert(stem) {
            calendars.push(EdsCalendar { name: format!("{name} (cannot be read)"), color, events: Vec::new() });
        }
    }
    Ok(calendars)
}

/// Display name and colour from the EDS source file, or `None` when the calendar is
/// switched off. The local calendar lives in `calendar/system/` but its source file is
/// `system-calendar.source`; other calendars use `<dir>.source`.
fn source_info(config_dir: &Path, dir_name: &str) -> Option<(String, Color32)> {
    let mut candidates = vec![format!("{dir_name}.source")];
    if dir_name == "system" {
        candidates.insert(0, "system-calendar.source".to_owned());
    }
    for candidate in candidates {
        // lint-allow(swallowed-error): the next candidate file is tried; a missing one is the normal case
        let Ok(text) = fs::read_to_string(config_dir.join(candidate)) else {
            continue;
        };
        if !text.contains("[Calendar]") {
            continue;
        }
        if source_field(&text, "Enabled").as_deref() == Some("false") {
            return None;
        }
        // unticked in GNOME Calendar's list: hidden there, so hidden here too
        if section_field(&text, "Calendar", "Selected").as_deref() == Some("false") {
            return None;
        }
        let name = display_name(&text).unwrap_or_else(|| dir_name.to_owned());
        let color = source_field(&text, "Color")
            .and_then(|c| parse_hex_color(&c))
            .unwrap_or(DEFAULT_COLOR);
        return Some((name, color));
    }
    Some((dir_name.to_owned(), DEFAULT_COLOR))
}

/// The display name in the user's language when the source file has it
/// (`DisplayName[nl_BE]`, then `DisplayName[nl]`), else the plain one.
fn display_name(text: &str) -> Option<String> {
    let lang = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
        .unwrap_or_default();
    let full = lang.split(['.', '@']).next().unwrap_or("");
    let short = full.split('_').next().unwrap_or("");
    [full, short]
        .iter()
        .filter(|l| !l.is_empty() && **l != "C" && **l != "POSIX")
        .find_map(|l| source_field(text, &format!("DisplayName[{l}]")))
        .or_else(|| source_field(text, "DisplayName"))
}

fn source_field(text: &str, key: &str) -> Option<String> {
    text.lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
        .map(str::to_owned)
}

/// `key` inside `[section]` only (the same key can sit in several sections).
fn section_field(text: &str, section: &str, key: &str) -> Option<String> {
    let head = format!("[{section}]");
    let mut inside = false;
    for line in text.lines() {
        let line = line.trim_end();
        if line.starts_with('[') {
            inside = line == head;
        } else if inside && let Some(v) = line.strip_prefix(key).and_then(|r| r.strip_prefix('=')) {
            return Some(v.to_owned());
        }
    }
    None
}

fn parse_hex_color(s: &str) -> Option<Color32> {
    let s = s.trim().strip_prefix('#')?;
    if s.len() != 6 || !s.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some(Color32::from_rgb(r, g, b))
}

// ------------------------------------------------------------------ date-times

/// Which clock a DTSTART-like value is on.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Zone {
    /// `VALUE=DATE`: a whole day.
    Date,
    /// No zone given: the local wall clock.
    Floating,
    Utc,
    Named(chrono_tz::Tz),
}

/// A DTSTART / RECURRENCE-ID / EXDATE / RDATE value as written, plus its zone.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Stamp {
    naive: NaiveDateTime,
    zone: Zone,
}

/// A point shown on the calendar: the local day, and the local time unless all-day.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct LocalWhen {
    date: NaiveDate,
    time: Option<NaiveTime>,
}

impl LocalWhen {
    /// As one moment to order and shift by (all-day: that midnight).
    fn at(self) -> NaiveDateTime {
        self.date.and_time(self.time.unwrap_or(NaiveTime::MIN))
    }
}

/// A time zone name as EDS and others write it: "Europe/Brussels", but also
/// "/freeassociation.sourceforge.net/Tzfile/Europe/Brussels". Unknown names → `None`.
fn resolve_tz(name: &str) -> Option<chrono_tz::Tz> {
    let name = name.trim().trim_matches('"');
    if let Some(iana) = windows_zone(name) {
        return iana.parse().ok();
    }
    if let Some(tz) = outlook_display_zone(name) {
        return Some(tz);
    }
    let parts: Vec<&str> = name.split('/').filter(|p| !p.is_empty()).collect();
    (0..parts.len()).find_map(|i| parts[i..].join("/").parse().ok())
}

/// Windows zone names (Outlook / Teams invites) to IANA names, from CLDR's
/// windowsZones table (the "001" main zone of each); the common ones.
const WINDOWS_ZONES: &[(&str, &str)] = &[
    ("Dateline Standard Time", "Etc/GMT+12"),
    ("Hawaiian Standard Time", "Pacific/Honolulu"),
    ("Alaskan Standard Time", "America/Anchorage"),
    ("Pacific Standard Time", "America/Los_Angeles"),
    ("US Mountain Standard Time", "America/Phoenix"),
    ("Mountain Standard Time", "America/Denver"),
    ("Central America Standard Time", "America/Guatemala"),
    ("Central Standard Time", "America/Chicago"),
    ("Central Standard Time (Mexico)", "America/Mexico_City"),
    ("Canada Central Standard Time", "America/Regina"),
    ("SA Pacific Standard Time", "America/Bogota"),
    ("Eastern Standard Time", "America/New_York"),
    ("US Eastern Standard Time", "America/Indianapolis"),
    ("Atlantic Standard Time", "America/Halifax"),
    ("Newfoundland Standard Time", "America/St_Johns"),
    ("E. South America Standard Time", "America/Sao_Paulo"),
    ("Argentina Standard Time", "America/Buenos_Aires"),
    ("UTC", "Etc/UTC"),
    ("Coordinated Universal Time", "Etc/UTC"),
    ("GMT Standard Time", "Europe/London"),
    ("Greenwich Standard Time", "Atlantic/Reykjavik"),
    ("W. Europe Standard Time", "Europe/Berlin"),
    ("Central Europe Standard Time", "Europe/Budapest"),
    ("Romance Standard Time", "Europe/Paris"),
    ("Central European Standard Time", "Europe/Warsaw"),
    ("W. Central Africa Standard Time", "Africa/Lagos"),
    ("GTB Standard Time", "Europe/Bucharest"),
    ("E. Europe Standard Time", "Europe/Chisinau"),
    ("FLE Standard Time", "Europe/Kiev"),
    ("Egypt Standard Time", "Africa/Cairo"),
    ("South Africa Standard Time", "Africa/Johannesburg"),
    ("Israel Standard Time", "Asia/Jerusalem"),
    ("Turkey Standard Time", "Europe/Istanbul"),
    ("Russian Standard Time", "Europe/Moscow"),
    ("Arab Standard Time", "Asia/Riyadh"),
    ("Arabian Standard Time", "Asia/Dubai"),
    ("Iran Standard Time", "Asia/Tehran"),
    ("Pakistan Standard Time", "Asia/Karachi"),
    ("India Standard Time", "Asia/Calcutta"),
    ("Nepal Standard Time", "Asia/Katmandu"),
    ("Bangladesh Standard Time", "Asia/Dhaka"),
    ("SE Asia Standard Time", "Asia/Bangkok"),
    ("China Standard Time", "Asia/Shanghai"),
    ("Singapore Standard Time", "Asia/Singapore"),
    ("Taipei Standard Time", "Asia/Taipei"),
    ("Tokyo Standard Time", "Asia/Tokyo"),
    ("Korea Standard Time", "Asia/Seoul"),
    ("W. Australia Standard Time", "Australia/Perth"),
    ("Cen. Australia Standard Time", "Australia/Adelaide"),
    ("AUS Central Standard Time", "Australia/Darwin"),
    ("E. Australia Standard Time", "Australia/Brisbane"),
    ("AUS Eastern Standard Time", "Australia/Sydney"),
    ("New Zealand Standard Time", "Pacific/Auckland"),
    // more of CLDR's main zones (an invite in one of these was read as local time)
    ("E. Africa Standard Time", "Africa/Nairobi"),
    ("Arabic Standard Time", "Asia/Baghdad"),
    ("Pacific SA Standard Time", "America/Santiago"),
    ("SA Eastern Standard Time", "America/Cayenne"),
    ("SA Western Standard Time", "America/La_Paz"),
    ("Middle East Standard Time", "Asia/Beirut"),
    ("Morocco Standard Time", "Africa/Casablanca"),
    ("Jordan Standard Time", "Asia/Amman"),
    ("Syria Standard Time", "Asia/Damascus"),
    ("Georgian Standard Time", "Asia/Tbilisi"),
    ("Azerbaijan Standard Time", "Asia/Baku"),
    ("Caucasus Standard Time", "Asia/Yerevan"),
    ("Afghanistan Standard Time", "Asia/Kabul"),
    ("West Asia Standard Time", "Asia/Tashkent"),
    ("Sri Lanka Standard Time", "Asia/Colombo"),
    ("Myanmar Standard Time", "Asia/Rangoon"),
    ("Tasmania Standard Time", "Australia/Hobart"),
    ("West Pacific Standard Time", "Pacific/Port_Moresby"),
    ("Fiji Standard Time", "Pacific/Fiji"),
    ("Tonga Standard Time", "Pacific/Tongatapu"),
    ("Venezuela Standard Time", "America/Caracas"),
    ("Paraguay Standard Time", "America/Asuncion"),
    ("Montevideo Standard Time", "America/Montevideo"),
    ("Cuba Standard Time", "America/Havana"),
    ("Pacific Standard Time (Mexico)", "America/Tijuana"),
    ("Azores Standard Time", "Atlantic/Azores"),
    ("Cape Verde Standard Time", "Atlantic/Cape_Verde"),
    ("Namibia Standard Time", "Africa/Windhoek"),
    ("Libya Standard Time", "Africa/Tripoli"),
    ("Sudan Standard Time", "Africa/Khartoum"),
    ("Mauritius Standard Time", "Indian/Mauritius"),
    ("Belarus Standard Time", "Europe/Minsk"),
    ("Kaliningrad Standard Time", "Europe/Kaliningrad"),
    ("Ekaterinburg Standard Time", "Asia/Yekaterinburg"),
    ("N. Central Asia Standard Time", "Asia/Novosibirsk"),
    ("North Asia Standard Time", "Asia/Krasnoyarsk"),
    ("North Asia East Standard Time", "Asia/Irkutsk"),
    ("Yakutsk Standard Time", "Asia/Yakutsk"),
    ("Vladivostok Standard Time", "Asia/Vladivostok"),
    ("Ulaanbaatar Standard Time", "Asia/Ulaanbaatar"),
];

/// Outlook also writes the zone as shown in Windows, `TZID="(UTC-05:00) Eastern Time
/// (US & Canada)"`. The common names are known (with their clock changes); any other gives a fixed zone from its
/// whole-hour offset, nearer than local time (a half-hour offset stays unknown).
fn outlook_display_zone(name: &str) -> Option<chrono_tz::Tz> {
    const NAMES: &[(&str, &str)] = &[
        ("Eastern Time (US & Canada)", "America/New_York"),
        ("Central Time (US & Canada)", "America/Chicago"),
        ("Mountain Time (US & Canada)", "America/Denver"),
        ("Pacific Time (US & Canada)", "America/Los_Angeles"),
        ("Dublin, Edinburgh, Lisbon, London", "Europe/London"),
        ("Amsterdam, Berlin, Bern, Rome, Stockholm, Vienna", "Europe/Berlin"),
        ("Brussels, Copenhagen, Madrid, Paris", "Europe/Paris"),
        ("Belgrade, Bratislava, Budapest, Ljubljana, Prague", "Europe/Budapest"),
        ("Sarajevo, Skopje, Warsaw, Zagreb", "Europe/Warsaw"),
        ("Athens, Bucharest", "Europe/Bucharest"),
        ("Helsinki, Kyiv, Riga, Sofia, Tallinn, Vilnius", "Europe/Kiev"),
        ("Coordinated Universal Time", "Etc/UTC"),
    ];
    let rest = name.strip_prefix("(UTC").or_else(|| name.strip_prefix("(GMT"))?;
    let (offset, place) = rest.split_once(')')?;
    if let Some((_, iana)) = NAMES.iter().find(|(n, _)| n.eq_ignore_ascii_case(place.trim())) {
        return iana.parse().ok();
    }
    let offset = offset.trim();
    if offset.is_empty() {
        return "Etc/UTC".parse().ok();
    }
    let sign = match offset.chars().next()? {
        '+' => "-", // Etc/GMT-1 is UTC+1 (POSIX signs)
        '-' | '−' => "+",
        _ => return None,
    };
    let (h, m) = offset[offset.chars().next()?.len_utf8()..].split_once(':')?;
    let h: u32 = h.parse().ok()?;
    if m != "00" || h > 14 {
        return None;
    }
    if h == 0 { "Etc/UTC".parse().ok() } else { format!("Etc/GMT{sign}{h}").parse().ok() }
}

fn windows_zone(name: &str) -> Option<&'static str> {
    WINDOWS_ZONES.iter().find(|(w, _)| w.eq_ignore_ascii_case(name)).map(|(_, iana)| *iana)
}

fn param<'a>(params: &'a str, key: &str) -> Option<&'a str> {
    params.split(';').find_map(|p| {
        let (k, v) = p.split_once('=')?;
        k.eq_ignore_ascii_case(key).then(|| v.trim_matches('"'))
    })
}

/// One value ("20261027", "20261027T061500", "20261027T061500Z") with its parameters.
fn parse_stamp(value: &str, params: &str) -> Option<Stamp> {
    let v = value.trim();
    if !v.is_ascii() || v.len() < 8 {
        return None;
    }
    let date = NaiveDate::parse_from_str(&v[..8], "%Y%m%d").ok()?;
    let is_date = v.len() == 8 || param(params, "VALUE").is_some_and(|x| x.eq_ignore_ascii_case("DATE"));
    if is_date {
        return Some(Stamp { naive: date.and_time(NaiveTime::MIN), zone: Zone::Date });
    }
    // "...Z"; a lowercase "z" (some exporters) is the same UTC mark
    let (body, utc) = match v.strip_suffix(['Z', 'z']) {
        Some(b) => (b, true),
        None => (v, false),
    };
    let naive = NaiveDateTime::parse_from_str(body, "%Y%m%dT%H%M%S").ok()?;
    let zone = if utc {
        Zone::Utc
    } else {
        match param(params, "TZID") {
            // a zone we do not know (e.g. a Windows name): read it as local time
            Some(name) => resolve_tz(name).map_or(Zone::Floating, Zone::Named),
            None => Zone::Floating,
        }
    };
    Some(Stamp { naive, zone })
}

/// A wall-clock time in `tz`; in a DST gap the time an hour later (as clocks do).
pub(crate) fn wall<T: TimeZone>(tz: &T, naive: NaiveDateTime) -> Option<DateTime<T>> {
    tz.from_local_datetime(&naive)
        .earliest()
        .or_else(|| tz.from_local_datetime(&(naive + chrono::Duration::hours(1))).earliest())
}

impl Stamp {
    fn to_local(self) -> Option<LocalWhen> {
        let local = match self.zone {
            Zone::Date => {
                return Some(LocalWhen { date: self.naive.date(), time: None });
            }
            // the same DST-gap shift as `to_rrule`, else an override (RECURRENCE-ID)
            // of an occurrence in the gap never matches the expanded one
            Zone::Floating => wall(&Local, self.naive).map_or(self.naive, |d| d.naive_local()),
            Zone::Utc => Utc.from_utc_datetime(&self.naive).with_timezone(&Local).naive_local(),
            Zone::Named(tz) => wall(&tz, self.naive)?.with_timezone(&Local).naive_local(),
        };
        Some(LocalWhen { date: local.date(), time: Some(local.time()) })
    }

    /// The same moment for the rrule crate (floating on the local clock). All-day dates
    /// on UTC, a clock without DST: only the date counts, and in zones that move the
    /// clock at midnight (Cairo, Havana, Beirut, Santiago) local 00:00 does not exist
    /// on the switch day, so the crate dropped that day's occurrence.
    fn to_rrule(self) -> Option<DateTime<rrule::Tz>> {
        match self.zone {
            Zone::Date => Some(rrule::Tz::UTC.from_utc_datetime(&self.naive)),
            Zone::Floating => wall(&rrule::Tz::LOCAL, self.naive),
            Zone::Utc => Some(rrule::Tz::UTC.from_utc_datetime(&self.naive)),
            Zone::Named(tz) => wall(&rrule::Tz::Tz(tz), self.naive),
        }
    }
}

/// The calendar day of a shown occurrence on the series' own clock: an
/// `EXDATE;VALUE=DATE` names that day, not the one in this PC's time zone (an evening
/// event in New York is the next morning here).
fn day_in_zone(w: LocalWhen, zone: Zone) -> NaiveDate {
    let Some(t) = w.time else { return w.date };
    let Some(here) = Local.from_local_datetime(&w.date.and_time(t)).earliest() else { return w.date };
    match zone {
        Zone::Date | Zone::Floating => w.date,
        Zone::Utc => here.with_timezone(&Utc).date_naive(),
        Zone::Named(tz) => here.with_timezone(&tz).date_naive(),
    }
}

/// Back from an rrule occurrence to what the calendar shows.
fn occurrence_local(dt: &DateTime<rrule::Tz>, all_day: bool) -> LocalWhen {
    // all-day series run on UTC (see `Stamp::to_rrule`): the date as it is
    if all_day {
        return LocalWhen { date: dt.naive_utc().date(), time: None };
    }
    let local = dt.with_timezone(&Local).naive_local();
    LocalWhen { date: local.date(), time: Some(local.time()) }
}

// ------------------------------------------------------------------ parsing

/// One content line split up: name, parameters (without the leading ';'), value.
/// The value starts at the first ':' outside double quotes.
fn split_line(line: &str) -> Option<(&str, &str, &str)> {
    let mut quoted = false;
    let colon = line.char_indices().find_map(|(i, c)| {
        match c {
            '"' => quoted = !quoted,
            ':' if !quoted => return Some(i),
            _ => {}
        }
        None
    })?;
    let head = &line[..colon];
    let value = &line[colon + 1..];
    let (name, params) = head.split_once(';').unwrap_or((head, ""));
    Some((name, params, value))
}

#[derive(Default, Debug)]
struct RawEvent {
    uid: String,
    summary: String,
    status: String,
    start: Option<Stamp>,
    end: Option<Stamp>,
    rrule: Option<String>,
    rdates: Vec<Stamp>,
    exdates: Vec<Stamp>,
    recurrence_id: Option<Stamp>,
    /// RECURRENCE-ID;RANGE=THISANDFUTURE: this occurrence and all later ones change
    this_and_future: bool,
    /// DURATION, when the event gives one instead of DTEND.
    duration: Option<chrono::Duration>,
}

fn raw_events(text: &str) -> Vec<RawEvent> {
    let mut out = Vec::new();
    let mut cur: Option<RawEvent> = None;
    // components inside a VEVENT (VALARM, ...) have their own SUMMARY etc.: skip them
    let mut nested = 0usize;
    for line in unfold(text) {
        let Some((name, params, value)) = split_line(&line) else { continue };
        let name = name.to_ascii_uppercase();
        match (name.as_str(), cur.is_some()) {
            ("BEGIN", false) if value.eq_ignore_ascii_case("VEVENT") => {
                cur = Some(RawEvent::default());
                nested = 0;
            }
            // a VEVENT without its END: the next one must not be swallowed as a nested part
            ("BEGIN", true) if nested == 0 && value.eq_ignore_ascii_case("VEVENT") => {
                out.extend(cur.replace(RawEvent::default()));
            }
            ("BEGIN", true) => nested += 1,
            ("END", true) if nested > 0 => nested -= 1,
            ("END", true) => {
                if value.eq_ignore_ascii_case("VEVENT") {
                    out.extend(cur.take());
                }
            }
            (_, true) if nested == 0 => {
                let ev = cur.as_mut().expect("checked");
                match name.as_str() {
                    "UID" => ev.uid = value.to_owned(),
                    "SUMMARY" => ev.summary = unescape_ical(value),
                    "STATUS" => ev.status = value.trim().to_ascii_uppercase(),
                    "DTSTART" => ev.start = parse_stamp(value, params),
                    "DTEND" => ev.end = parse_stamp(value, params),
                    "RRULE" => ev.rrule = Some(value.to_owned()),
                    "DURATION" => ev.duration = parse_duration(value),
                    "RECURRENCE-ID" => {
                        ev.recurrence_id = parse_stamp(value, params);
                        ev.this_and_future =
                            param(params, "RANGE").is_some_and(|v| v.trim().eq_ignore_ascii_case("THISANDFUTURE"));
                    }
                    "RDATE" | "EXDATE" => {
                        // VALUE=PERIOD ("20261201T100000Z/PT1H", or start/end): the start
                        let list = value
                            .split(',')
                            .filter_map(|v| parse_stamp(v.split('/').next().unwrap_or(v), params));
                        if name == "RDATE" {
                            ev.rdates.extend(list);
                        } else {
                            ev.exdates.extend(list);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    // a cut-off file: its last VEVENT has no END (tolerated before the next BEGIN too)
    out.extend(cur.take());
    out
}

/// Where a stamp falls in a series: for an all-day one the day as written, at midnight
/// (Exchange writes "RECURRENCE-ID;TZID=...:20261215T000000": midnight in a zone west
/// of this one is the morning here, which missed that day and moved the later ones),
/// else the local moment.
fn series_point(s: Stamp, all_day: bool) -> Option<NaiveDateTime> {
    if all_day { Some(s.naive.date().and_time(NaiveTime::MIN)) } else { s.to_local().map(|l| l.at()) }
}

/// Every event in an .ics text as the calendar shows it, with repeating events
/// expanded over the window around `today`.
pub fn parse_ics(text: &str, today: NaiveDate) -> Vec<EdsEvent> {
    let raws = raw_events(text);
    // UID ties an override to its series; events without one (hand-made or imported
    // files) all shared the key "", so one's override hid another's occurrence
    let keyed = |r: &&RawEvent| !r.uid.is_empty();
    let from = today - Days::new(WINDOW_BACK_DAYS);
    let to = today + Days::new(WINDOW_AHEAD_DAYS);

    // occurrences that were changed or cancelled one by one, per event (UID)
    let overridden: HashSet<(&str, LocalWhen)> = raws
        .iter()
        // (a THISANDFUTURE change moves its occurrence through the series instead)
        .filter(keyed)
        .filter(|r| !r.this_and_future)
        .filter_map(|r| Some((r.uid.as_str(), r.recurrence_id?.to_local()?)))
        .collect();
    // the same by day: an all-day series whose override names its day with a time
    // (RECURRENCE-ID;TZID=...:20261202T000000, as Exchange writes it). The day as
    // written: in an all-day series it is the day meant, and midnight in a zone east of
    // this one is the evening before here (it hid the wrong day, and showed both on it)
    let overridden_days: HashSet<(&str, NaiveDate)> = raws
        .iter()
        .filter(keyed)
        .filter(|r| !r.this_and_future)
        .filter_map(|r| Some((r.uid.as_str(), r.recurrence_id?.naive.date())))
        .collect();
    let is_overridden = |uid: &str, w: &LocalWhen, all_day: bool| {
        if all_day { overridden_days.contains(&(uid, w.date)) } else { overridden.contains(&(uid, *w)) }
    };
    // a cancelled series takes its moved occurrences with it (RFC 5546)
    let cancelled: HashSet<&str> = raws
        .iter()
        .filter(keyed)
        .filter(|r| r.recurrence_id.is_none() && r.status == "CANCELLED")
        .map(|r| r.uid.as_str())
        .collect();

    // the series an override (RECURRENCE-ID) belongs to: it may leave out what did not
    // change (the title, the length)
    let masters: HashMap<&str, &RawEvent> =
        raws.iter().filter(keyed).filter(|r| r.recurrence_id.is_none()).map(|r| (r.uid.as_str(), r)).collect();

    // RECURRENCE-ID;RANGE=THISANDFUTURE: that occurrence and every later one take the
    // change (moved by as much, new title or length), per series sorted by the day
    let mut futures: HashMap<&str, Vec<(NaiveDateTime, &RawEvent)>> = HashMap::new();
    for r in raws.iter().filter(keyed).filter(|r| r.this_and_future) {
        let all_day = masters.get(r.uid.as_str()).and_then(|m| m.start).is_some_and(|s| s.zone == Zone::Date);
        if let Some(at) = r.recurrence_id.and_then(|s| series_point(s, all_day)) {
            futures.entry(r.uid.as_str()).or_default().push((at, r));
        }
    }
    for v in futures.values_mut() {
        v.sort_by_key(|(at, _)| *at);
    }

    let mut events = Vec::new();
    for r in &raws {
        // a THISANDFUTURE change is shown through its series below
        if r.this_and_future && r.recurrence_id.is_some() && masters.contains_key(r.uid.as_str()) {
            continue;
        }
        let master = r.recurrence_id.and_then(|_| masters.get(r.uid.as_str()).copied());
        let summary = if r.summary.is_empty() { master.map_or("", |m| m.summary.as_str()) } else { r.summary.as_str() };
        // a title-less event (a tap on a time slot) is still the user's entry
        let summary = if summary.is_empty() { "(no title)" } else { summary };
        if r.status == "CANCELLED" || (r.recurrence_id.is_some() && cancelled.contains(r.uid.as_str())) {
            continue;
        }
        let Some(start) = r.start.or(r.recurrence_id) else { continue };
        let all_day = start.zone == Zone::Date;
        let repeating = r.recurrence_id.is_none() && (r.rrule.is_some() || !r.rdates.is_empty());
        let own = shape_of(r, master, start);
        // (an occurrence that began before the window can reach into it)
        let expand_from = from.checked_sub_days(Days::new(own.span)).unwrap_or(from);
        let mut whens: Vec<LocalWhen> = match (&r.rrule, r.recurrence_id) {
            (Some(rule), None) => expand(rule, r, start, expand_from, to, today)
                .into_iter()
                .filter(|w| !is_overridden(r.uid.as_str(), w, all_day))
                .collect(),
            // RDATEs without a rule: the start plus each extra date, minus EXDATEs
            (None, None) if !r.rdates.is_empty() => {
                let ex: HashSet<LocalWhen> = r.exdates.iter().filter_map(|s| s.to_local()).collect();
                // all-day: the day as written (see `overridden_days`)
                let ex_days: HashSet<NaiveDate> = r.exdates.iter().map(|s| s.naive.date()).collect();
                let mut v: Vec<LocalWhen> = std::iter::once(start)
                    .chain(r.rdates.iter().copied())
                    .filter_map(|s| s.to_local())
                    .filter(|w| if all_day { !ex_days.contains(&w.date) } else { !ex.contains(w) })
                    .filter(|w| !is_overridden(r.uid.as_str(), w, all_day))
                    .collect();
                v.sort_by_key(|w| (w.date, w.time));
                v.dedup();
                v
            }
            _ => start.to_local().into_iter().collect(),
        };
        // an all-day series: an EXDATE names its day, also when written as midnight in a
        // zone (EXDATE;TZID=...:20261202T000000): rrule compares exact moments, which only
        // meet when that zone's midnight is this one's
        if all_day && !r.exdates.is_empty() {
            let ex_days: HashSet<NaiveDate> = r.exdates.iter().map(|s| s.naive.date()).collect();
            whens.retain(|w| !ex_days.contains(&w.date));
        }
        // EXDATE;VALUE=DATE on a timed series: that whole day (on the series' clock) is
        // left out (as a date it never equals a timed occurrence)
        if !all_day {
            let ex_days: HashSet<NaiveDate> =
                r.exdates.iter().filter(|s| s.zone == Zone::Date).map(|s| s.naive.date()).collect();
            if !ex_days.is_empty() {
                whens.retain(|w| !ex_days.contains(&day_in_zone(*w, start.zone)));
            }
        }
        let changes = if repeating { futures.get(r.uid.as_str()) } else { None };
        // a repeating event is shown inside the window (it may run on for ever); a
        // single one on all its days, also long ago
        let (lo, hi) = if repeating { (from, to) } else { (NaiveDate::MIN, NaiveDate::MAX) };
        let mut budget = MAX_SERIES_DAYS;
        for w in whens {
            // the last THISANDFUTURE change at or before this occurrence
            let change = changes.and_then(|v| v.iter().rev().find(|(at, _)| *at <= w.at())).map(|(_, c)| *c);
            let (w, summary, shape) = match change {
                Some(c) if c.status == "CANCELLED" => continue,
                Some(c) => {
                    let from_at = c.recurrence_id.and_then(|s| series_point(s, all_day));
                    let to_at = c.start.and_then(|s| series_point(s, all_day));
                    let shift = match (from_at, to_at) {
                        (Some(a), Some(b)) => b - a,
                        _ => chrono::TimeDelta::zero(),
                    };
                    let Some(moved) = w.at().checked_add_signed(shift) else { continue };
                    let w = LocalWhen { date: moved.date(), time: w.time.map(|_| moved.time()) };
                    let summary = if c.summary.is_empty() { summary } else { c.summary.as_str() };
                    let shape = if c.end.is_some() || c.duration.is_some() {
                        shape_of(c, Some(r), c.start.unwrap_or(start))
                    } else {
                        own
                    };
                    (w, summary, shape)
                }
                None => (w, summary, own),
            };
            let span = shape.span_at(w);
            // only the days inside [lo, hi], from the first one there
            let first = w.date.max(lo);
            let Some(last) = w.date.checked_add_days(Days::new(span - 1)) else { continue };
            let last = last.min(hi);
            let mut date = first;
            while date <= last {
                if repeating {
                    if budget == 0 {
                        break;
                    }
                    budget -= 1;
                }
                events.push(EdsEvent {
                    summary: summary.to_owned(),
                    date,
                    // the start time on the first day only: a party 22:00-01:30 showed
                    // "22:00 Party" on Saturday too, among that day's real 22:00 events.
                    // A later day lists it untimed, at the top, as already running.
                    time: if date == w.date {
                        w.time.map(|t| t.format("%H:%M").to_string()).unwrap_or_default()
                    } else {
                        String::new()
                    },
                });
                let Some(next) = date.succ_opt() else { break };
                date = next;
            }
        }
    }
    events
}

/// How long one occurrence of an event lasts on the calendar.
#[derive(Clone, Copy)]
struct Shape {
    /// days shown, for an occurrence at the event's own start
    span: u64,
    /// a timed event's local length: each occurrence reaches the days from its own
    /// local start (a series from another zone can cross midnight here on some weeks
    /// only, around clock changes)
    length: Option<chrono::TimeDelta>,
}

impl Shape {
    fn span_at(self, w: LocalWhen) -> u64 {
        let (Some(len), Some(t)) = (self.length, w.time) else { return self.span };
        match w.date.and_time(t).checked_add_signed(len) {
            Some(e) => {
                let mut days = (e.date() - w.date).num_days();
                if e.time() > NaiveTime::MIN {
                    days += 1;
                }
                (days.max(1) as u64).min(MAX_SPAN_DAYS)
            }
            None => self.span,
        }
    }
}

/// How long a series' events last from its DTSTART and DTEND. On one clock the wall
/// times are subtracted (a DST change inside keeps the clock length); on two clocks
/// (a TZID start, a UTC end) the moments are, else a 1 h event in New York ending in
/// UTC would last 6 h.
fn series_length(start: Stamp, end: Stamp) -> Option<chrono::Duration> {
    if start.zone == end.zone {
        return Some(end.naive - start.naive);
    }
    Some(end.to_rrule()?.with_timezone(&Utc) - start.to_rrule()?.with_timezone(&Utc))
}

/// The length of event `r` (an override without DTEND or DURATION keeps the length of
/// its series `master`). An event over several days shows on each: all-day DTEND is
/// the day after, a timed one that ends at midnight does not reach into that day.
fn shape_of(r: &RawEvent, master: Option<&RawEvent>, start: Stamp) -> Shape {
    let all_day = start.zone == Zone::Date;
    let duration = r.duration.or_else(|| {
        let m = master.filter(|_| r.end.is_none())?;
        m.duration.or_else(|| series_length(m.start?, m.end?))
    });
    let end = r.end.or_else(|| {
        let d = duration?;
        Some(Stamp { naive: start.naive.checked_add_signed(d)?, zone: start.zone })
    });
    let span = match end {
        Some(end) if all_day => {
            let days = (end.naive.date() - start.naive.date()).num_days();
            (days.max(1) as u64).min(MAX_SPAN_DAYS)
        }
        Some(end) => match (start.to_local(), end.to_local()) {
            (Some(a), Some(b)) => {
                let mut days = (b.date - a.date).num_days();
                if b.time.is_some_and(|t| t > NaiveTime::MIN) {
                    days += 1;
                }
                (days.max(1) as u64).min(MAX_SPAN_DAYS)
            }
            _ => 1,
        },
        None => 1,
    };
    let length = match (all_day, end.and_then(|e| e.to_local()), start.to_local()) {
        (false, Some(LocalWhen { date: bd, time: Some(bt) }), Some(LocalWhen { date: ad, time: Some(at) })) => {
            Some(bd.and_time(bt) - ad.and_time(at)).filter(|d| *d > chrono::TimeDelta::zero())
        }
        _ => None,
    };
    Shape { span, length }
}

/// The occurrences of a repeating event between `from` and `to` (local days).
fn expand(rule: &str, r: &RawEvent, start: Stamp, from: NaiveDate, to: NaiveDate, today: NaiveDate) -> Vec<LocalWhen> {
    let all_day = start.zone == Zone::Date;
    // an RRULE is ASCII: the rrule crate slices a BYDAY value by bytes and panics on a
    // character like "−" in it, and the whole calendar then failed at every refresh
    // because of one event. Such a rule is unreadable: the event is shown once.
    if !rule.is_ascii() {
        eprintln!("tempus: calendar: non-ASCII RRULE of event {:?}", r.uid);
        return start.to_local().into_iter().collect();
    }
    let Some(dt_start) = start.to_rrule() else { return Vec::new() };
    // UNTIL is read here and given in the zone the rrule crate wants (UTC for zoned
    // starts, local for floating ones): written UNTILs are often a bit off from that.
    let mut until = None;
    let mut until_bad = false;
    let parts: Vec<&str> = rule
        .split(';')
        .filter(|p| match p.split_once('=') {
            Some((k, v)) if k.eq_ignore_ascii_case("UNTIL") => {
                // an UNTIL without a zone is on the start's clock (all-day: UTC, as the
                // series is expanded there)
                let start_clock = if all_day { Zone::Utc } else { start.zone };
                until = parse_stamp(v, "").and_then(|s| {
                    match s.zone {
                        // a date UNTIL includes that whole day
                        Zone::Date => Stamp {
                            naive: s.naive.date().and_hms_opt(23, 59, 59).expect("valid"),
                            zone: start_clock,
                        },
                        Zone::Floating => Stamp { zone: start_clock, ..s },
                        _ => s,
                    }
                    .to_rrule()
                });
                until_bad = until.is_none();
                false
            }
            _ => true,
        })
        .collect();
    // an UNTIL that cannot be read ("...z", "2026-12-03", empty): without it the series
    // would run on endlessly; shown once, as an unreadable rule is
    if until_bad {
        return start.to_local().into_iter().collect();
    }
    // A start in the spring clock jump (02:30 on that day) is moved an hour on for the
    // crate, which then copies 03:30 into every later occurrence. Giving the written
    // time as BYHOUR/BYMINUTE/BYSECOND makes it build each day's time itself (daily or
    // longer rules without their own BY-time only).
    let mut parts: Vec<String> = parts.iter().map(|p| (*p).to_owned()).collect();
    let in_gap = match start.zone {
        Zone::Floating => Local.from_local_datetime(&start.naive).earliest().is_none(),
        Zone::Named(tz) => tz.from_local_datetime(&start.naive).earliest().is_none(),
        Zone::Date | Zone::Utc => false,
    };
    let key_of = |p: &String| p.split_once('=').map(|(k, _)| k.trim().to_ascii_uppercase()).unwrap_or_default();
    let daily_or_longer = parts.iter().any(|p| {
        key_of(p) == "FREQ"
            && p.split_once('=').is_some_and(|(_, v)| {
                matches!(v.trim().to_ascii_uppercase().as_str(), "DAILY" | "WEEKLY" | "MONTHLY" | "YEARLY")
            })
    });
    if in_gap && daily_or_longer && !parts.iter().any(|p| matches!(key_of(p).as_str(), "BYHOUR" | "BYMINUTE" | "BYSECOND")) {
        use chrono::Timelike as _;
        let t = start.naive.time();
        parts.push(format!("BYHOUR={}", t.hour()));
        parts.push(format!("BYMINUTE={}", t.minute()));
        parts.push(format!("BYSECOND={}", t.second()));
    }
    let parsed: Result<rrule::RRule<rrule::Unvalidated>, _> = parts.join(";").parse();
    let Ok(mut rr) = parsed else {
        // the event by its UID, not its title: stderr goes to the journal, which keeps it on
        // disk, also while the Day card is locked
        eprintln!("tempus: calendar: cannot read RRULE {rule:?} of event {:?}", r.uid);
        return start.to_local().into_iter().collect();
    };
    if let Some(u) = until {
        rr = rr.until(if dt_start.timezone().is_local() {
            u.with_timezone(&rrule::Tz::LOCAL)
        } else {
            u.with_timezone(&rrule::Tz::UTC)
        });
    }
    // RFC 5545: DTSTART is always the first occurrence, also when the rule does not hit
    // it (a Tuesday start with BYDAY=MO); the crate leaves it out. It is added below,
    // and with COUNT it is one of the counted ones: the rule then gives one fewer
    // (COUNT=3 from a Tuesday on Mondays is that Tuesday and two Mondays, not three
    // Mondays). A start the rule does hit is the same moment: the set merges equal ones.
    let mut only_start = false;
    if let Some(n) = rr.get_count() {
        let first = rr.clone().build(dt_start).ok().and_then(|s| s.all(1).dates.first().copied());
        if first != Some(dt_start) {
            if n <= 1 {
                only_start = true;
            } else {
                rr = rr.count(n - 1);
            }
        }
    }
    let built = if only_start { Ok(rrule::RRuleSet::new(dt_start)) } else { rr.build(dt_start) };
    let mut set = match built {
        Ok(s) => s,
        Err(e) => {
            eprintln!("tempus: calendar: RRULE of event {:?}: {e}", r.uid);
            return start.to_local().into_iter().collect();
        }
    };
    for x in r.exdates.iter().filter_map(|s| s.to_rrule()) {
        set = set.exdate(x);
    }
    for x in r.rdates.iter().filter_map(|s| s.to_rrule()) {
        set = set.rdate(x);
    }
    set = set.rdate(dt_start);
    let edge = |d: NaiveDate| {
        if all_day {
            Some(rrule::Tz::UTC.from_utc_datetime(&d.and_time(NaiveTime::MIN)))
        } else {
            wall(&rrule::Tz::LOCAL, d.and_time(NaiveTime::MIN))
        }
    };
    // the cap counts from the start of a range: today onwards first (a series with
    // dozens a day would use it up before today even from a month ago), then the last
    // month, then the older part. `today` is the day the window is made around, not the
    // clock (a test's fixed day, a parse just after midnight)
    let today = today.clamp(from, to + Days::new(1));
    let recent = (today - Days::new(40)).clamp(from, today);
    let mut dates = Vec::new();
    for (a, b) in [(today, to + Days::new(1)), (recent, today), (from, recent)] {
        if a >= b {
            continue;
        }
        let left = MAX_OCCURRENCES.saturating_sub(dates.len() as u16);
        if left == 0 {
            break;
        }
        match (edge(a), edge(b)) {
            (Some(a), Some(b)) => dates.extend(set.clone().after(a).before(b).all(left).dates),
            _ => {
                dates.extend(set.clone().all(left).dates);
                break;
            }
        }
    }
    dates.sort();
    let mut out: Vec<LocalWhen> = dates.iter().map(|d| occurrence_local(d, all_day)).collect();
    out.dedup();
    out
}

/// Unfold on raw bytes: drop every line break that is followed by a space or tab.
fn unfold_bytes(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let brk = match (b[i], b.get(i + 1)) {
            (b'\r', Some(b'\n')) => 2,
            (b'\n', _) => 1,
            _ => 0,
        };
        if brk > 0 && matches!(b.get(i + brk), Some(b' ' | b'\t')) {
            i += brk + 1;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

/// DURATION ("P3D", "PT1H30M", "P1W", "P1DT2H"); a negative one is ignored.
fn parse_duration(v: &str) -> Option<chrono::Duration> {
    let v = v.trim();
    let v = v.strip_prefix('+').unwrap_or(v);
    let rest = v.strip_prefix('P')?;
    let mut secs: i64 = 0;
    let mut num = String::new();
    let mut in_time = false;
    for c in rest.chars() {
        match c {
            '0'..='9' => num.push(c),
            'T' => in_time = true,
            'W' | 'D' | 'H' | 'M' | 'S' => {
                let n: i64 = num.parse().ok()?;
                num.clear();
                // checked: one absurd DURATION must not panic the whole calendar fetch
                let unit = match (c, in_time) {
                    ('W', false) => 7 * 86400,
                    ('D', false) => 86400,
                    ('H', true) => 3600,
                    ('M', true) => 60,
                    ('S', true) => 1,
                    _ => return None,
                };
                secs = secs.checked_add(n.checked_mul(unit)?)?;
            }
            _ => return None,
        }
    }
    if !num.is_empty() {
        return None;
    }
    chrono::Duration::try_seconds(secs)
}

/// Unfold iCalendar continuation lines (a leading space or tab is the fold marker).
fn unfold(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix([' ', '\t'])
            && let Some(last) = out.last_mut()
        {
            last.push_str(rest);
        } else {
            out.push(line.to_owned());
        }
    }
    out
}

fn unescape_ical(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some(',') => out.push(','),
                Some(';') => out.push(';'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Datelike as _;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    const TODAY: (i32, u32, u32) = (2026, 11, 27);

    fn parse(ics: &str) -> Vec<EdsEvent> {
        parse_ics(ics, d(TODAY.0, TODAY.1, TODAY.2))
    }

    #[test]
    fn events_without_a_uid_do_not_hide_each_other() {
        let ics = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nSUMMARY:I\nDTSTART:20261130T100000\nRRULE:FREQ=DAILY;COUNT=2\nEND:VEVENT\n\
                   BEGIN:VEVENT\nSUMMARY:J\nDTSTART:20261201T120000\nRRULE:FREQ=DAILY;COUNT=2\nEND:VEVENT\n\
                   BEGIN:VEVENT\nSUMMARY:J moved\nRECURRENCE-ID:20261201T100000\nDTSTART:20261201T150000\nEND:VEVENT\nEND:VCALENDAR\n";
        let ev = parse(ics);
        // I's second day stays: the override (without a UID) belongs to no series
        assert_eq!(ev.iter().filter(|e| e.summary == "I").count(), 2);
    }

    fn vevent(lines: &str) -> String {
        format!("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\n{lines}END:VEVENT\r\nEND:VCALENDAR\r\n")
    }

    /// The local time of a UTC/zoned moment, as the calendar should show it.
    fn local_of<T: TimeZone>(dt: DateTime<T>) -> (NaiveDate, String) {
        let l = dt.with_timezone(&Local);
        (l.date_naive(), l.format("%H:%M").to_string())
    }

    #[test]
    fn unfold_continuation() {
        let text = "SUMMARY:Call the bank about the refund \n tomorrow\nDTSTART:20261211T100000\n";
        let lines = unfold(text);
        assert_eq!(
            lines[0],
            "SUMMARY:Call the bank about the refund tomorrow"
        );
        assert_eq!(lines[1], "DTSTART:20261211T100000");
    }

    #[test]
    fn unfold_crlf() {
        let text = "A:one\r\n two\r\nB:three\r\n";
        assert_eq!(unfold(text), vec!["A:onetwo", "B:three"]);
    }

    #[test]
    fn stamps() {
        let s = parse_stamp("20261027T061500", "").unwrap();
        assert_eq!(s.zone, Zone::Floating);
        assert_eq!(
            s.to_local(),
            Some(LocalWhen { date: d(2026, 10, 27), time: NaiveTime::from_hms_opt(6, 15, 0) })
        );
        assert_eq!(parse_stamp("20261027", "").unwrap().zone, Zone::Date);
        assert_eq!(parse_stamp("20261027", "VALUE=DATE").unwrap().to_local().unwrap().time, None);
        assert_eq!(parse_stamp("bad", ""), None);
        assert_eq!(parse_stamp("", ""), None);
        // non-ASCII must not panic on byte slicing
        assert_eq!(parse_stamp("2026é1027T0615", ""), None);
        assert_eq!(parse_stamp("ééééééééé", ""), None);
        assert_eq!(parse_stamp("20261027T2561", ""), None);
    }

    #[test]
    fn utc_is_shown_in_local_time() {
        let ev = parse(&vevent("DTSTART:20261126T053000Z\r\nSUMMARY:UTC\r\n"));
        let want = local_of(Utc.with_ymd_and_hms(2026, 11, 26, 5, 30, 0).unwrap());
        assert_eq!((ev[0].date, ev[0].time.clone()), want);
    }

    #[test]
    fn tzid_is_converted_also_with_eds_prefix() {
        for tzid in ["America/New_York", "/freeassociation.sourceforge.net/Tzfile/America/New_York"] {
            let ev = parse(&vevent(&format!(
                "DTSTART;TZID={tzid}:20261226T140000\r\nSUMMARY:NY\r\n"
            )));
            let ny = chrono_tz::America::New_York.with_ymd_and_hms(2026, 12, 26, 14, 0, 0).unwrap();
            assert_eq!((ev[0].date, ev[0].time.clone()), local_of(ny), "{tzid}");
        }
        // unknown zone names fall back to the wall-clock time as written
        let ev = parse(&vevent("DTSTART;TZID=\"Nowhere Standard Time\":20261226T140000\r\nSUMMARY:W\r\n"));
        assert_eq!(ev[0].time, "14:00");
    }

    #[test]
    fn start_in_the_spring_gap_keeps_its_time_later() {
        let ev = parse(&vevent(
            "DTSTART;TZID=Europe/Brussels:20270328T023000\r\nRRULE:FREQ=DAILY;COUNT=3\r\nSUMMARY:G\r\n",
        ));
        let bx = chrono_tz::Europe::Brussels;
        let want: Vec<_> = [
            bx.with_ymd_and_hms(2027, 3, 28, 3, 30, 0).unwrap(),
            bx.with_ymd_and_hms(2027, 3, 29, 2, 30, 0).unwrap(),
            bx.with_ymd_and_hms(2027, 3, 30, 2, 30, 0).unwrap(),
        ]
        .into_iter()
        .map(local_of)
        .collect();
        let got: Vec<_> = ev.iter().map(|e| (e.date, e.time.clone())).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn hex_color() {
        assert_eq!(parse_hex_color("#62a0ea"), Some(Color32::from_rgb(0x62, 0xa0, 0xea)));
        assert_eq!(parse_hex_color("nope"), None);
        assert_eq!(parse_hex_color("#fff"), None);
        assert_eq!(parse_hex_color("#ééé"), None); // 6 bytes, not 6 hex digits
    }

    #[test]
    fn ical_unescape() {
        assert_eq!(unescape_ical("hello\\nworld"), "hello\nworld");
        assert_eq!(unescape_ical("a\\,b\\;c\\\\d"), "a,b;c\\d");
        assert_eq!(unescape_ical("no escapes"), "no escapes");
        assert_eq!(unescape_ical("\\\\n"), "\\n");
    }

    #[test]
    fn parse_vevents() {
        let ics = "\
BEGIN:VCALENDAR\r\n\
VERSION:2.0\r\n\
BEGIN:VEVENT\r\n\
UID:test-1\r\n\
DTSTART:20261126T063000\r\n\
SUMMARY:Wake up\r\n\
BEGIN:VALARM\r\n\
ACTION:EMAIL\r\n\
SUMMARY:alarm text, not the event\r\n\
END:VALARM\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:test-2\r\n\
DTSTART:20261211T100000\r\n\
SUMMARY:Dentist\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";
        let events = parse(ics);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].summary, "Wake up");
        assert_eq!(events[0].date, d(2026, 11, 26));
        assert_eq!(events[0].time, "06:30");
        assert_eq!(events[1].summary, "Dentist");
        assert_eq!(events[1].date, d(2026, 12, 11));
        assert_eq!(events[1].time, "10:00");
    }

    #[test]
    fn allday_and_multi_day() {
        let ev = parse(&vevent("DTSTART;VALUE=DATE:20261225\r\nDTEND;VALUE=DATE:20261226\r\nSUMMARY:Christmas\r\n"));
        assert_eq!(ev.len(), 1);
        assert_eq!((ev[0].date, ev[0].time.as_str()), (d(2026, 12, 25), ""));
        let ev = parse(&vevent("DTSTART;VALUE=DATE:20261228\r\nDTEND;VALUE=DATE:20261231\r\nSUMMARY:Trip\r\n"));
        let days: Vec<_> = ev.iter().map(|e| e.date).collect();
        assert_eq!(days, vec![d(2026, 12, 28), d(2026, 12, 29), d(2026, 12, 30)]);
    }

    #[test]
    fn skip_no_summary_and_cancelled() {
        let ev = parse("BEGIN:VEVENT\r\nDTSTART:20261225\r\nEND:VEVENT\r\n");
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].summary, "(no title)");
        assert!(parse(&vevent("DTSTART:20261225T100000\r\nSUMMARY:Off\r\nSTATUS:CANCELLED\r\n")).is_empty());
    }

    #[test]
    fn start_off_the_rule_is_still_the_first_occurrence() {
        // 1 Dec 2026 is a Tuesday, the rule says Mondays: RFC 5545 keeps the start
        let ev = parse(&vevent("UID:o\r\nDTSTART:20261201T100000\r\nRRULE:FREQ=WEEKLY;BYDAY=MO\r\nSUMMARY:Off\r\n"));
        let days: Vec<NaiveDate> = ev.iter().map(|e| e.date).collect();
        assert!(days.contains(&d(2026, 12, 1)), "{days:?}");
        assert!(days.contains(&d(2026, 12, 7)));
        // a start the rule hits is not doubled
        let ev = parse(&vevent("UID:p\r\nDTSTART:20261130T100000\r\nRRULE:FREQ=WEEKLY;BYDAY=MO\r\nSUMMARY:On\r\n"));
        assert_eq!(ev.iter().filter(|e| e.date == d(2026, 11, 30)).count(), 1);
    }

    #[test]
    fn event_without_end_does_not_swallow_the_next() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nDTSTART:20261225\r\nSUMMARY:A\r\nBEGIN:VEVENT\r\nDTSTART:20261226\r\nSUMMARY:B\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let ev = parse(ics);
        assert_eq!(ev.len(), 2, "{ev:?}");
    }

    #[test]
    fn windows_zone_names() {
        assert_eq!(resolve_tz("Eastern Standard Time"), Some(chrono_tz::America::New_York));
        assert_eq!(resolve_tz("\"Romance Standard Time\""), Some(chrono_tz::Europe::Paris));
        assert_eq!(resolve_tz("Europe/Brussels"), Some(chrono_tz::Europe::Brussels));
        // every name in the table is one chrono-tz knows
        for (w, iana) in WINDOWS_ZONES {
            assert!(iana.parse::<chrono_tz::Tz>().is_ok(), "{w} -> {iana}");
        }
        // Outlook's display form
        let tz = |n: &str| resolve_tz(n).map(|t| t.name().to_owned());
        assert_eq!(tz("\"(UTC-05:00) Eastern Time (US & Canada)\"").as_deref(), Some("America/New_York"));
        assert_eq!(tz("(UTC+01:00) Brussels, Copenhagen, Madrid, Paris").as_deref(), Some("Europe/Paris"));
        assert_eq!(tz("(UTC+03:00) Nairobi").as_deref(), Some("Etc/GMT-3"));
        assert_eq!(tz("(UTC) Coordinated Universal Time").as_deref(), Some("Etc/UTC"));
        assert_eq!(tz("(UTC+05:30) Chennai, Kolkata, Mumbai, New Delhi"), None);
        assert_eq!(tz("E. Africa Standard Time").as_deref(), Some("Africa/Nairobi"));
    }

    #[test]
    fn many_a_day_still_shows_today() {
        // 6 a day from a year ago: the cap used to run out months before today
        let today = chrono::Local::now().date_naive();
        let start = (today - Days::new(365)).format("%Y%m%d");
        let ev = parse_ics(
            &vevent(&format!(
                "UID:h\r\nDTSTART:{start}T060000\r\nRRULE:FREQ=HOURLY;INTERVAL=3;BYHOUR=6,9,12,15,18,21\r\nSUMMARY:Often\r\n"
            )),
            today,
        );
        assert!(ev.iter().any(|e| e.date == today), "no occurrence today");
        assert!(ev.iter().any(|e| e.date == today + Days::new(7)));
    }

    #[test]
    fn weekly_with_exdate_count() {
        let ev = parse(&vevent(
            "UID:w\r\nDTSTART:20261130T090000\r\nRRULE:FREQ=WEEKLY;COUNT=4\r\n\
             EXDATE:20261207T090000\r\nSUMMARY:Standup\r\n",
        ));
        let days: Vec<_> = ev.iter().map(|e| e.date).collect();
        assert_eq!(days, vec![d(2026, 11, 30), d(2026, 12, 14), d(2026, 12, 21)]);
        assert!(ev.iter().all(|e| e.time == "09:00" && e.date.weekday() == chrono::Weekday::Mon));
    }

    #[test]
    fn until_includes_the_last_occurrence() {
        // GNOME writes UNTIL as the last start in UTC: 09:00 Brussels = 08:00Z in winter
        let ev = parse(&vevent(
            "UID:u\r\nDTSTART;TZID=Europe/Brussels:20261201T090000\r\n\
             RRULE:FREQ=DAILY;UNTIL=20261203T080000Z\r\nSUMMARY:Three days\r\n",
        ));
        assert_eq!(ev.len(), 3, "{ev:?}");
        // a date-only UNTIL includes that day
        let ev = parse(&vevent(
            "UID:v\r\nDTSTART;VALUE=DATE:20261201\r\nRRULE:FREQ=DAILY;UNTIL=20261203\r\nSUMMARY:D\r\n",
        ));
        let days: Vec<_> = ev.iter().map(|e| (e.date, e.time.as_str())).collect();
        assert_eq!(days, vec![(d(2026, 12, 1), ""), (d(2026, 12, 2), ""), (d(2026, 12, 3), "")]);
    }

    #[test]
    fn an_all_day_series_keeps_the_day_the_clock_skips_midnight() {
        // Cairo moves its clock at 00:00 on the last Friday of April (30 April 2027):
        // with the series on the local clock that Friday was lost there (TZ=Africa/Cairo)
        let ev = parse(&vevent("UID:c\r\nDTSTART;VALUE=DATE:20270402\r\nRRULE:FREQ=WEEKLY;BYDAY=FR;COUNT=5\r\nSUMMARY:Fri\r\n"));
        let days: Vec<_> = ev.iter().map(|e| e.date).collect();
        assert_eq!(days, [2, 9, 16, 23, 30].map(|n| d(2027, 4, n)).to_vec());
        assert!(ev.iter().all(|e| e.time.is_empty()));
    }

    #[test]
    fn a_rule_with_a_non_ascii_character_costs_only_that_event() {
        // the rrule crate slices BYDAY by bytes and panicked on "−" (a minus sign typed or
        // pasted for a hyphen): the whole calendar then failed at every refresh
        let ev = parse(&vevent(
            "UID:w\r\nDTSTART:20261201T100000\r\nRRULE:FREQ=WEEKLY;COUNT=5;BYDAY=T−U\r\nSUMMARY:Odd\r\n",
        ));
        assert_eq!(ev.len(), 1, "shown once, as an unreadable rule is");
        let ok = parse(&vevent("UID:x\r\nDTSTART:20261201T100000\r\nRRULE:FREQ=DAILY;COUNT=3\r\nSUMMARY:Fine\r\n"));
        assert_eq!(ok.len(), 3);
    }

    #[test]
    fn moved_and_cancelled_occurrences() {
        let ics = "BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\nUID:m\r\nDTSTART:20261201T100000\r\nRRULE:FREQ=DAILY;COUNT=4\r\nSUMMARY:Daily\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:m\r\nRECURRENCE-ID:20261202T100000\r\nDTSTART:20261202T150000\r\nSUMMARY:Daily (moved)\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:m\r\nRECURRENCE-ID:20261203T100000\r\nDTSTART:20261203T100000\r\nSTATUS:CANCELLED\r\nSUMMARY:Daily\r\nEND:VEVENT\r\n\
END:VCALENDAR\r\n";
        let mut ev: Vec<_> = parse(ics).into_iter().map(|e| (e.date, e.time, e.summary)).collect();
        ev.sort();
        assert_eq!(
            ev,
            vec![
                (d(2026, 12, 1), "10:00".into(), "Daily".into()),
                (d(2026, 12, 2), "15:00".into(), "Daily (moved)".into()),
                (d(2026, 12, 4), "10:00".into(), "Daily".into()),
            ]
        );
    }

    #[test]
    fn endless_rule_stays_in_the_window() {
        let ev = parse(&vevent("UID:e\r\nDTSTART;VALUE=DATE:20200101\r\nRRULE:FREQ=DAILY\r\nSUMMARY:Every day\r\n"));
        let today = d(TODAY.0, TODAY.1, TODAY.2);
        assert!(!ev.is_empty());
        assert!(ev.iter().all(|e| e.date >= today - Days::new(WINDOW_BACK_DAYS)
            && e.date <= today + Days::new(WINDOW_AHEAD_DAYS)));
        assert!(ev.iter().any(|e| e.date == today));
        // monthly on the last Friday, yearly birthdays
        let ev = parse(&vevent("UID:f\r\nDTSTART:20261127T180000\r\nRRULE:FREQ=MONTHLY;BYDAY=-1FR\r\nSUMMARY:Drinks\r\n"));
        assert!(ev.iter().any(|e| e.date == d(2026, 12, 25)));
        let ev = parse(&vevent("UID:b\r\nDTSTART;VALUE=DATE:19900305\r\nRRULE:FREQ=YEARLY\r\nSUMMARY:Bday\r\n"));
        assert!(ev.iter().any(|e| e.date == d(2027, 3, 5)));
    }

    #[test]
    fn bad_rule_keeps_the_first_date() {
        let ev = parse(&vevent("UID:x\r\nDTSTART:20261201T100000\r\nRRULE:FREQ=SOMETIMES\r\nSUMMARY:Odd\r\n"));
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].date, d(2026, 12, 1));
    }

    #[test]
    fn source_names() {
        let dir = std::env::temp_dir().join(format!("tempus-eds-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("system-calendar.source"),
            "[Data Source]\nDisplayName=Personal\nDisplayName[nl]=Persoonlijk\nEnabled=true\n[Calendar]\nColor=#62a0ea\n",
        )
        .unwrap();
        fs::write(dir.join("off.source"), "[Data Source]\nEnabled=false\n[Calendar]\n").unwrap();
        fs::write(dir.join("hidden.source"), "[Data Source]\nEnabled=true\n[Calendar]\nSelected=false\n").unwrap();
        fs::write(dir.join("shown.source"), "[Data Source]\nSelected=false\n[Calendar]\nSelected=true\n").unwrap();
        let (name, color) = source_info(&dir, "system").unwrap();
        assert!(name == "Personal" || name == "Persoonlijk", "{name}");
        assert_eq!(color, Color32::from_rgb(0x62, 0xa0, 0xea));
        assert!(source_info(&dir, "off").is_none());
        assert!(source_info(&dir, "hidden").is_none());
        assert!(source_info(&dir, "shown").is_some());
        assert_eq!(source_info(&dir, "other").unwrap().0, "other");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn quoted_colon_in_params() {
        assert_eq!(
            split_line("DTSTART;TZID=\"a:b\":20261201T100000"),
            Some(("DTSTART", "TZID=\"a:b\"", "20261201T100000"))
        );
    }

    #[test]
    fn rdates_without_a_rule() {
        let ics = "BEGIN:VEVENT\nUID:r1\nSUMMARY:Extra\nDTSTART:20261201T100000\nRDATE:20261205T100000,20261219T100000\nEXDATE:20261219T100000\nEND:VEVENT\n";
        let ev = parse_ics(ics, d(2026, 11, 27));
        let dates: Vec<NaiveDate> = ev.iter().map(|e| e.date).collect();
        assert_eq!(dates, vec![d(2026, 12, 1), d(2026, 12, 5)]);
    }

    #[test]
    fn period_rdates_and_date_exdates() {
        // RDATE as periods: their start counts
        let ics = "BEGIN:VEVENT\nUID:p\nSUMMARY:Talk\nDTSTART:20261201T100000\n\
RDATE;VALUE=PERIOD:20261205T100000/PT1H,20261206T100000/20261206T110000\nEND:VEVENT\n";
        let dates: Vec<NaiveDate> = parse_ics(ics, d(2026, 11, 27)).iter().map(|e| e.date).collect();
        assert_eq!(dates, vec![d(2026, 12, 1), d(2026, 12, 5), d(2026, 12, 6)]);
        // a date EXDATE on a timed series leaves out that whole day
        let ev = parse(&vevent(
            "UID:x\r\nDTSTART:20261130T090000\r\nRRULE:FREQ=DAILY;COUNT=4\r\n\
             EXDATE;VALUE=DATE:20261201,20261203\r\nSUMMARY:Standup\r\n",
        ));
        let days: Vec<_> = ev.iter().map(|e| e.date).collect();
        assert_eq!(days, vec![d(2026, 11, 30), d(2026, 12, 2)]);
        let ics = "BEGIN:VEVENT\nUID:y\nSUMMARY:Extra\nDTSTART:20261201T100000\nRDATE:20261205T100000\nEXDATE;VALUE=DATE:20261205\nEND:VEVENT\n";
        let dates: Vec<NaiveDate> = parse_ics(ics, d(2026, 11, 27)).iter().map(|e| e.date).collect();
        assert_eq!(dates, vec![d(2026, 12, 1)]);
    }

    #[test]
    fn a_date_exdate_names_the_day_on_the_series_clock() {
        // 20:00 in New York on 1 Dec is 2 Dec 02:00 in Brussels: still "1 Dec" for an
        // EXDATE;VALUE=DATE of that series, whatever this PC's zone is
        let ny = chrono_tz::America::New_York;
        let at = |day: u32| Stamp {
            naive: d(2026, 12, day).and_hms_opt(20, 0, 0).unwrap(),
            zone: Zone::Named(ny),
        };
        for day in [1, 2] {
            let w = at(day).to_local().unwrap();
            assert_eq!(day_in_zone(w, Zone::Named(ny)), d(2026, 12, day));
        }
        let w = Stamp { naive: d(2026, 12, 1).and_hms_opt(23, 30, 0).unwrap(), zone: Zone::Utc }.to_local().unwrap();
        assert_eq!(day_in_zone(w, Zone::Utc), d(2026, 12, 1));
    }

    #[test]
    fn a_series_length_on_two_clocks_counts_the_moments() {
        let ny = Zone::Named("America/New_York".parse().unwrap());
        let start = Stamp { naive: d(2026, 12, 1).and_hms_opt(22, 0, 0).unwrap(), zone: ny };
        // 22:00 in New York (UTC-5) is 03:00 UTC: one hour
        let end = Stamp { naive: d(2026, 12, 2).and_hms_opt(4, 0, 0).unwrap(), zone: Zone::Utc };
        assert_eq!(series_length(start, end), Some(chrono::Duration::hours(1)));
        // one clock: the wall times
        let end = Stamp { naive: d(2026, 12, 1).and_hms_opt(23, 30, 0).unwrap(), zone: ny };
        assert_eq!(series_length(start, end), Some(chrono::Duration::minutes(90)));
    }

    #[test]
    fn count_includes_a_start_the_rule_does_not_hit() {
        let dates = |rule: &str| {
            let ics = format!("BEGIN:VEVENT\nUID:c\nSUMMARY:S\nDTSTART:20261201T100000\nRRULE:{rule}\nEND:VEVENT\n");
            let mut v: Vec<_> = parse(&ics).into_iter().map(|e| e.date).collect();
            v.sort();
            v
        };
        // 1 Dec 2026 is a Tuesday: that day and two Mondays (RFC 5545 3.3.10)
        assert_eq!(dates("FREQ=WEEKLY;BYDAY=MO;COUNT=3"), [d(2026, 12, 1), d(2026, 12, 7), d(2026, 12, 14)]);
        assert_eq!(dates("FREQ=WEEKLY;BYDAY=MO;COUNT=1"), [d(2026, 12, 1)]);
        // a start the rule hits is counted once
        assert_eq!(dates("FREQ=WEEKLY;BYDAY=TU;COUNT=2"), [d(2026, 12, 1), d(2026, 12, 8)]);
        // a lowercase UTC mark is read too
        let ics = "BEGIN:VEVENT\nUID:z\nSUMMARY:Z\nDTSTART:20261201T090000z\nEND:VEVENT\n";
        assert_eq!(parse(ics).len(), 1);
    }

    #[test]
    fn a_cut_off_file_keeps_its_last_event() {
        let ics = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:a\nSUMMARY:First\nDTSTART:20261201T100000\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:b\nSUMMARY:Last\nDTSTART:20261202T100000\n";
        let mut names: Vec<_> = parse(ics).into_iter().map(|e| e.summary).collect();
        names.sort();
        assert_eq!(names, ["First", "Last"]);
    }

    #[test]
    fn override_without_summary_keeps_the_series_title_and_length() {
        let ics = "BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\nUID:m\r\nDTSTART:20261201T200000\r\nDTEND:20261202T080000\r\nRRULE:FREQ=WEEKLY;COUNT=2\r\nSUMMARY:Night shift\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:m\r\nRECURRENCE-ID:20261208T200000\r\nDTSTART:20261208T210000\r\nEND:VEVENT\r\n\
END:VCALENDAR\r\n";
        let mut ev: Vec<_> = parse(ics).into_iter().map(|e| (e.date, e.time, e.summary)).collect();
        ev.sort();
        let n = |s: &str| s.to_owned();
        assert_eq!(
            ev,
            vec![
                (d(2026, 12, 1), n("20:00"), n("Night shift")),
                // the morning after: still running, no start time of its own
                (d(2026, 12, 2), n(""), n("Night shift")),
                (d(2026, 12, 8), n("21:00"), n("Night shift")),
                (d(2026, 12, 9), n(""), n("Night shift")),
            ]
        );
    }

    #[test]
    fn all_day_series_with_a_timed_override_moves_the_day() {
        let ics = "BEGIN:VEVENT\nUID:w\nSUMMARY:Bins\nDTSTART;VALUE=DATE:20261201\nRRULE:FREQ=WEEKLY;COUNT=2\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:w\nRECURRENCE-ID;TZID=Europe/Brussels:20261208T000000\nDTSTART;VALUE=DATE:20261209\nEND:VEVENT\n";
        let mut days: Vec<_> = parse(ics).into_iter().map(|e| e.date).collect();
        days.sort();
        assert_eq!(days, vec![d(2026, 12, 1), d(2026, 12, 9)], "moved, not twice");
    }

    #[test]
    fn all_day_overrides_and_exdates_written_in_a_far_zone_name_their_own_day() {
        // midnight at UTC+14 is the day before almost everywhere else
        let ics = "BEGIN:VEVENT\nUID:z\nSUMMARY:Day\nDTSTART;VALUE=DATE:20261201\nRRULE:FREQ=DAILY;COUNT=5\n\
EXDATE;TZID=Pacific/Kiritimati:20261204T000000\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:z\nRECURRENCE-ID;TZID=Pacific/Kiritimati:20261202T000000\nDTSTART;VALUE=DATE:20261202\nSUMMARY:Moved\nEND:VEVENT\n";
        let ev = parse(ics);
        let of = |s: &str| {
            let mut v: Vec<_> = ev.iter().filter(|e| e.summary == s).map(|e| e.date).collect();
            v.sort();
            v
        };
        assert_eq!(of("Day"), vec![d(2026, 12, 1), d(2026, 12, 3), d(2026, 12, 5)], "2nd moved, 4th left out");
        assert_eq!(of("Moved"), vec![d(2026, 12, 2)]);
    }

    #[test]
    fn an_all_day_this_and_future_change_counts_from_the_day_as_written() {
        // midnight in New York is the morning (or evening before) elsewhere
        let ics = "BEGIN:VEVENT\nUID:t\nSUMMARY:Day\nDTSTART;VALUE=DATE:20261213\nRRULE:FREQ=DAILY;COUNT=5\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:t\nRECURRENCE-ID;RANGE=THISANDFUTURE;TZID=America/New_York:20261215T000000\n\
DTSTART;VALUE=DATE:20261216\nSUMMARY:Later\nEND:VEVENT\n";
        let ev = parse(ics);
        let of = |s: &str| {
            let mut v: Vec<_> = ev.iter().filter(|e| e.summary == s).map(|e| e.date).collect();
            v.sort();
            v
        };
        assert_eq!(of("Day"), vec![d(2026, 12, 13), d(2026, 12, 14)]);
        assert_eq!(of("Later"), vec![d(2026, 12, 16), d(2026, 12, 17), d(2026, 12, 18)], "a day later, from the 15th");
    }

    #[test]
    fn a_cancelled_series_takes_its_moved_occurrences_along() {
        let ics = "BEGIN:VEVENT\nUID:c\nSUMMARY:Sync\nSTATUS:CANCELLED\nDTSTART:20261201T100000\nRRULE:FREQ=WEEKLY;COUNT=3\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:c\nRECURRENCE-ID:20261208T100000\nDTSTART:20261208T150000\nEND:VEVENT\n";
        assert!(parse(ics).is_empty());
    }

    #[test]
    fn an_unreadable_until_does_not_make_the_series_endless() {
        let ics = "BEGIN:VEVENT\nUID:u\nSUMMARY:Class\nDTSTART:20261201T100000\nRRULE:FREQ=DAILY;UNTIL=2026-12-03\nEND:VEVENT\n";
        assert_eq!(parse(ics).len(), 1);
    }

    #[test]
    fn timed_and_duration_events_span_days() {
        let ics = "BEGIN:VEVENT\nUID:a\nSUMMARY:Trip\nDTSTART:20261201T200000\nDTEND:20261203T100000\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:b\nSUMMARY:Off\nDTSTART;VALUE=DATE:20261228\nDURATION:P3D\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:c\nSUMMARY:Late\nDTSTART:20261210T220000\nDTEND:20261211T000000\nEND:VEVENT\n";
        let ev = parse_ics(ics, d(2026, 11, 27));
        let of = |s: &str| ev.iter().filter(|e| e.summary == s).map(|e| e.date).collect::<Vec<_>>();
        assert_eq!(of("Trip"), vec![d(2026, 12, 1), d(2026, 12, 2), d(2026, 12, 3)]);
        assert_eq!(of("Off"), vec![d(2026, 12, 28), d(2026, 12, 29), d(2026, 12, 30)]);
        assert_eq!(of("Late"), vec![d(2026, 12, 10)]);
        assert_eq!(parse_duration("P1DT2H"), Some(chrono::Duration::hours(26)));
        // absurd ones are ignored, no panic
        assert_eq!(parse_duration("P999999999999D"), None);
        assert_eq!(parse_duration("PT9999999999999999S"), None);
        assert_eq!(parse_duration("P99999999999999999999D"), None);
        assert_eq!(parse_duration("-PT1H"), None);
    }

    #[test]
    fn this_and_future_changes_the_rest_of_the_series() {
        let ics = "BEGIN:VEVENT\nUID:f\nSUMMARY:Gym\nDTSTART:20261201T180000\nDTEND:20261201T190000\nRRULE:FREQ=WEEKLY;COUNT=4\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:f\nRECURRENCE-ID;RANGE=THISANDFUTURE:20261215T180000\nDTSTART:20261215T190000\nDTEND:20261215T200000\nSUMMARY:Gym late\nEND:VEVENT\n";
        let mut ev: Vec<_> = parse(ics).into_iter().map(|e| (e.date, e.time, e.summary)).collect();
        ev.sort();
        let n = |s: &str| s.to_owned();
        assert_eq!(
            ev,
            vec![
                (d(2026, 12, 1), n("18:00"), n("Gym")),
                (d(2026, 12, 8), n("18:00"), n("Gym")),
                (d(2026, 12, 15), n("19:00"), n("Gym late")),
                (d(2026, 12, 22), n("19:00"), n("Gym late")),
            ]
        );
        // cancelled from that day on
        let ics = "BEGIN:VEVENT\nUID:f\nSUMMARY:Gym\nDTSTART:20261201T180000\nRRULE:FREQ=WEEKLY;COUNT=4\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:f\nRECURRENCE-ID;RANGE=THISANDFUTURE:20261215T180000\nSTATUS:CANCELLED\nEND:VEVENT\n";
        let mut days: Vec<_> = parse(ics).into_iter().map(|e| e.date).collect();
        days.sort();
        assert_eq!(days, vec![d(2026, 12, 1), d(2026, 12, 8)]);
    }

    #[test]
    fn single_events_long_ago_and_long_ones_show() {
        let ics = "BEGIN:VEVENT\nUID:o\nSUMMARY:Wedding\nDTSTART;VALUE=DATE:20200606\nEND:VEVENT\n\
BEGIN:VEVENT\nUID:t\nSUMMARY:Term\nDTSTART;VALUE=DATE:20260901\nDTEND;VALUE=DATE:20270201\nEND:VEVENT\n";
        let ev = parse_ics(ics, d(2026, 11, 27));
        assert!(ev.iter().any(|e| e.summary == "Wedding" && e.date == d(2020, 6, 6)), "more than 400 days back");
        let term: Vec<_> = ev.iter().filter(|e| e.summary == "Term").map(|e| e.date).collect();
        assert_eq!(term.len(), 153, "1 Sep .. 31 Jan, past the old 62-day cap");
        assert_eq!(term.last(), Some(&d(2027, 1, 31)));
    }

    #[test]
    fn a_long_series_event_starting_before_the_window_shows_inside_it() {
        // a yearly event of 300 days that began before the window: its days inside it
        let ics = "BEGIN:VEVENT\nUID:y\nSUMMARY:Season\nDTSTART;VALUE=DATE:20250101\nDURATION:P300D\nRRULE:FREQ=YEARLY;COUNT=1\nEND:VEVENT\n";
        let today = d(2026, 11, 27);
        let ev = parse_ics(ics, today);
        let from = today - Days::new(WINDOW_BACK_DAYS);
        assert!(!ev.is_empty());
        assert!(ev.iter().all(|e| e.date >= from));
        assert_eq!(ev.iter().map(|e| e.date).min(), Some(from));
    }

    #[test]
    fn a_fold_inside_a_character_is_joined() {
        // "ä" = C3 A4, folded between its two bytes
        let raw = b"SUMMARY:ontv\xc3\r\n \xa4ngen\r\nX:1\r\n";
        let text = String::from_utf8_lossy(&unfold_bytes(raw)).into_owned();
        assert_eq!(text, "SUMMARY:ontvängen\r\nX:1\r\n");
    }
}
