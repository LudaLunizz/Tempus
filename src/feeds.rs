// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! News headlines (Google News RSS, one edition per country) and the weather (Open-Meteo).
//! Both are fetched on a background thread; the dashboard only reads the last result.
//! Only the edition code or the city name is sent; no account or key is needed.

#![forbid(unsafe_code)]

use chrono::{DateTime, Local, NaiveDate};
use eframe::egui;
use serde::Deserialize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A Google News country edition.
pub struct Edition {
    pub name: &'static str,
    /// `ceid` value, e.g. "BE:nl"; also what the settings store.
    pub code: &'static str,
    pub hl: &'static str,
}

pub const EDITIONS: &[Edition] = &[
    Edition {
        name: "Belgium (Nederlands)",
        code: "BE:nl",
        hl: "nl",
    },
    Edition {
        name: "Belgium (Français)",
        code: "BE:fr",
        hl: "fr",
    },
    Edition {
        name: "Netherlands",
        code: "NL:nl",
        hl: "nl",
    },
    Edition {
        name: "France",
        code: "FR:fr",
        hl: "fr",
    },
    Edition {
        name: "Germany",
        code: "DE:de",
        hl: "de",
    },
    Edition {
        name: "Austria",
        code: "AT:de",
        hl: "de",
    },
    Edition {
        name: "Switzerland (Deutsch)",
        code: "CH:de",
        hl: "de",
    },
    Edition {
        name: "Switzerland (Français)",
        code: "CH:fr",
        hl: "fr",
    },
    Edition {
        name: "United Kingdom",
        code: "GB:en",
        hl: "en-GB",
    },
    Edition {
        name: "Ireland",
        code: "IE:en",
        hl: "en-IE",
    },
    Edition {
        name: "United States",
        code: "US:en",
        hl: "en-US",
    },
    Edition {
        name: "Canada (English)",
        code: "CA:en",
        hl: "en-CA",
    },
    Edition {
        name: "Australia",
        code: "AU:en",
        hl: "en-AU",
    },
    Edition {
        name: "India",
        code: "IN:en",
        hl: "en-IN",
    },
    Edition {
        name: "Spain",
        code: "ES:es",
        hl: "es",
    },
    Edition {
        name: "Italy",
        code: "IT:it",
        hl: "it",
    },
    Edition {
        name: "Portugal",
        code: "PT:pt-150",
        hl: "pt-PT",
    },
    Edition {
        name: "Brazil",
        code: "BR:pt-419",
        hl: "pt-BR",
    },
    Edition {
        name: "Poland",
        code: "PL:pl",
        hl: "pl",
    },
    Edition {
        name: "Sweden",
        code: "SE:sv",
        hl: "sv",
    },
    Edition {
        name: "Norway",
        code: "NO:no",
        hl: "no",
    },
    Edition {
        name: "Denmark",
        code: "DK:da",
        hl: "da",
    },
    Edition {
        name: "Japan",
        code: "JP:ja",
        hl: "ja",
    },
];

pub fn edition(code: &str) -> Option<&'static Edition> {
    EDITIONS.iter().find(|e| e.code == code)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Headline {
    pub title: String,
    pub source: String,
    pub link: String,
    pub published: Option<DateTime<Local>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Day {
    pub date: NaiveDate,
    pub code: u8,
    pub max: f32,
    pub min: f32,
    /// Highest chance of rain that day, in percent; None when the service left it out
    /// (shown as "–", not "0%").
    pub rain: Option<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Weather {
    /// "Antwerp, Belgium"
    pub place: String,
    pub temp: f32,
    pub feels: f32,
    pub wind: f32,
    pub code: u8,
    pub is_day: bool,
    /// The city's offset from UTC when this came in: the forecast days are the city's own
    /// dates, so its "today" is not always the PC's.
    pub utc_offset: Option<i32>,
    pub days: Vec<Day>,
}

impl Weather {
    /// The city's date now (`fallback`, the PC's date, when the answer had no offset).
    /// Only for naming the days: a forecast that is old still gets the date of now.
    pub fn city_today(&self, fallback: chrono::NaiveDate) -> chrono::NaiveDate {
        let Some(off) = self.utc_offset else { return fallback };
        chrono::Utc::now()
            .checked_add_signed(chrono::Duration::seconds(i64::from(off)))
            .map_or(fallback, |t| t.date_naive())
    }
}

// ---------- background fetching ----------

pub struct FeedState<T> {
    pub data: Option<T>,
    pub error: Option<String>,
    pub busy: bool,
    /// Boot clock: an overnight suspend counts, so the data refreshes on wake-up.
    pub fetched: Option<crate::boot::Boot>,
    /// When `data` last came in (a failed fetch sets `fetched` but not this): the
    /// "updated N min ago" texts, so old data after an error does not look fresh.
    pub ok_at: Option<crate::boot::Boot>,
    /// Bumped each time new data comes in: views made from `data` are made again (the
    /// same number of days with the same ends still has a new close for today).
    pub arrived: u64,
    /// Failed tries in a row for the current key: the wait before the next one grows.
    failures: u32,
    /// What the data is for (edition code, city): a new key fetches at once.
    key: String,
    /// Bumped per fetch: only the newest one may store its answer and clear `busy`
    /// (the reload button can start one while another still runs).
    round: u64,
}

pub struct Feed<T> {
    state: Arc<Mutex<FeedState<T>>>,
}

impl<T: Send + 'static> Default for Feed<T> {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(FeedState {
                data: None,
                error: None,
                busy: false,
                fetched: None,
                ok_at: None,
                arrived: 0,
                failures: 0,
                key: String::new(),
                round: 0,
            })),
        }
    }
}

/// The wait after the `failures`-th failed try in a row: 2 minutes, doubling up to half an
/// hour. A town the geocoder does not know or an edition that is gone would else be asked
/// for every 2 minutes for as long as the window is open.
fn retry_wait(failures: u32) -> Duration {
    Duration::from_secs((120u64 << failures.saturating_sub(1).min(4)).min(1800))
}

/// How long to wait after the last try: `every` normally, the (capped) backoff after failures.
fn wait_for(failed: bool, failures: u32, every: Duration, cap: Duration) -> Duration {
    if failed { retry_wait(failures).min(cap) } else { every }
}

impl<T: Send + 'static> Feed<T> {
    /// True when a fetch for `key` should start now: another key (also while busy),
    /// never fetched, older than `every`, or after the backoff of a failed try (`retry_wait`).
    pub fn due(&self, key: &str, every: Duration) -> bool {
        self.due_capped(key, every, Duration::MAX)
    }

    /// [`due`](Self::due) with a ceiling on the wait after a failure: a feed that matters
    /// when the network is back (a price with an alert armed) is asked again after at
    /// most `cap`, not after the 16 or 30 minutes the doubling reaches.
    pub fn due_capped(&self, key: &str, every: Duration, cap: Duration) -> bool {
        let s = self.state.lock().expect("feed lock");
        // another key first: a fetch still running for the old key must not land under
        // the new one (its round no longer matches once the new fetch starts)
        if s.key != key {
            return true;
        }
        if s.busy {
            return false;
        }
        let wait = wait_for(s.error.is_some(), s.failures, every, cap);
        s.fetched.is_none_or(|t| t.elapsed() >= wait)
    }

    pub fn fetch(
        &self,
        ctx: &egui::Context,
        key: String,
        job: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) {
        let round = {
            let mut s = self.state.lock().expect("feed lock");
            if s.key != key {
                s.data = None;
                s.error = None;
                s.ok_at = None;
                s.failures = 0;
            }
            s.busy = true;
            s.key = key.clone();
            s.round += 1;
            s.round
        };
        let state = self.state.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            // a panic in the job must not leave the feed `busy` (and never refreshed) forever
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job))
                .unwrap_or_else(|_| Err("the fetch crashed; trying again later".to_owned()));
            let mut s = state.lock().expect("feed lock");
            if s.round != round {
                return; // a newer fetch runs; it stores the answer and clears `busy`
            }
            match res {
                Ok(d) => {
                    s.data = Some(d);
                    s.error = None;
                    s.failures = 0;
                    s.ok_at = Some(crate::boot::Boot::now());
                    s.arrived += 1;
                }
                Err(e) => {
                    s.error = Some(e);
                    s.failures = s.failures.saturating_add(1);
                }
            }
            s.fetched = Some(crate::boot::Boot::now());
            s.busy = false;
            ctx.request_repaint();
        });
    }

    /// A copy of the data held now, if it is for `key`.
    pub fn data_for(&self, key: &str) -> Option<T>
    where
        T: Clone,
    {
        let s = self.state.lock().expect("feed lock");
        if s.key == key { s.data.clone() } else { None }
    }

    pub fn with<R>(&self, f: impl FnOnce(&FeedState<T>) -> R) -> R {
        f(&self.state.lock().expect("feed lock"))
    }
}

// ---------- HTTP ----------

pub(crate) fn get(url: &str) -> Result<String, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .user_agent(concat!("Tempus/", env!("CARGO_PKG_VERSION")))
        // a 4xx/5xx is read too: its body says why (an exchange's rate limit, a bad market)
        .http_status_as_error(false)
        .build()
        .into();
    let mut resp = agent.get(url).call().map_err(|e| e.to_string())?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.body_mut().with_config().limit(64 * 1024).read_to_string().unwrap_or_default();
        return Err(http_error(status.as_u16(), status.canonical_reason().unwrap_or(""), &body));
    }
    resp.body_mut()
        .with_config()
        .limit(4 * 1024 * 1024)
        .read_to_string()
        .map_err(|e| e.to_string())
}

/// The error of an HTTP answer that is not a success: the server's own words when the
/// body is JSON with them (an exchange: `{"error":"..."}` or `{"message":"..."}`, Open-Meteo:
/// `{"error":true,"reason":"..."}`), else the status.
fn http_error(code: u16, reason: &str, body: &str) -> String {
    let v: Option<serde_json::Value> = serde_json::from_str(body).ok();
    let msg = v.as_ref().and_then(|v| {
        ["error", "reason", "message"]
            .iter()
            .find_map(|k| v.get(*k).and_then(|e| e.as_str()).map(|e| e.trim()).filter(|e| !e.is_empty()))
    });
    match msg {
        Some(m) => format!("HTTP {code}: {}", m.chars().take(300).collect::<String>()),
        None if reason.is_empty() => format!("HTTP {code}"),
        None => format!("HTTP {code} {reason}"),
    }
}

fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.trim().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ---------- news ----------

pub fn fetch_news(code: &str, max: usize) -> Result<Vec<Headline>, String> {
    let ed = edition(code).ok_or_else(|| format!("unknown news edition {code}"))?;
    let gl = code.split(':').next().unwrap_or("US");
    let url = format!(
        "https://news.google.com/rss?hl={}&gl={gl}&ceid={}",
        ed.hl,
        encode(code)
    );
    parse_rss(&get(&url)?, max)
}

pub fn parse_rss(xml: &str, max: usize) -> Result<Vec<Headline>, String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| format!("bad feed: {e}"))?;
    // all the text inside the element (`.text()` is only the first text node). A DTD
    // stays refused: its entities could blow a hostile feed up in memory.
    let child = |n: roxmltree::Node, name: &str| -> String {
        n.children()
            .find(|c| c.has_tag_name(name))
            .map(|c| c.descendants().filter_map(|d| if d.is_text() { d.text() } else { None }).collect::<String>())
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let mut out = Vec::new();
    for item in doc.descendants().filter(|n| n.has_tag_name("item")) {
        let mut title = child(item, "title");
        let source = child(item, "source");
        // Google News titles end in " - Source"
        if !source.is_empty()
            && let Some(t) = title.strip_suffix(&format!(" - {source}"))
        {
            title = t.trim_end().to_owned();
        }
        if title.is_empty() {
            continue;
        }
        let published = feed_date(&child(item, "pubDate")).map(|d| d.with_timezone(&Local));
        // the link is opened on a click: only a web page, never file:// or another
        // scheme a desktop handler would run
        let link = child(item, "link");
        let web = {
            let l = link.to_ascii_lowercase();
            l.starts_with("https://") || l.starts_with("http://")
        };
        out.push(Headline {
            title,
            source,
            link: if web { link } else { String::new() },
            published,
        });
        if out.len() == max {
            break;
        }
    }
    if out.is_empty() {
        return Err("the feed has no headlines".into());
    }
    Ok(out)
}

/// "5 min", "3 h", "2 d"
pub fn age(t: DateTime<Local>, now: DateTime<Local>) -> String {
    let m = (now - t).num_minutes().max(0);
    if m < 60 {
        format!("{m} min")
    } else if m < 48 * 60 {
        format!("{} h", m / 60)
    } else {
        format!("{} d", m / 1440)
    }
}

// ---------- weather ----------

#[derive(Deserialize)]
struct GeoResults {
    #[serde(default)]
    results: Vec<GeoPlace>,
}

#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct GeoPlace {
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
    #[serde(default)]
    pub country: String,
    /// The state or province ("Texas", "Maine"), so "Paris, Texas" can be told apart.
    #[serde(default)]
    pub admin1: String,
    /// ISO code ("US", "BE"), for "Portland, US".
    #[serde(default)]
    pub country_code: String,
}

impl GeoPlace {
    /// "Paris, Texas, United States": what the search list and the card show.
    pub fn label(&self) -> String {
        let admin = (self.admin1 != self.name).then_some(self.admin1.as_str());
        [Some(self.name.as_str()), admin, Some(self.country.as_str())]
            .into_iter()
            .flatten()
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[derive(Deserialize)]
struct Forecast {
    /// With `timezone=auto`: the city's offset from UTC, in seconds.
    #[serde(default)]
    utc_offset_seconds: Option<i32>,
    current: Current,
    daily: Daily,
}

/// Each may be `null` (a station without that reading): one missing figure must not
/// fail the whole card.
#[derive(Deserialize)]
struct Current {
    #[serde(default)]
    temperature_2m: Option<f32>,
    #[serde(default)]
    apparent_temperature: Option<f32>,
    #[serde(default)]
    weather_code: Option<u8>,
    #[serde(default)]
    wind_speed_10m: Option<f32>,
    #[serde(default)]
    is_day: Option<u8>,
}

/// Like `Current`: a `null` in one day's figures must not fail the whole card.
#[derive(Deserialize)]
struct Daily {
    time: Vec<NaiveDate>,
    #[serde(default)]
    weather_code: Vec<Option<u8>>,
    #[serde(default)]
    temperature_2m_max: Vec<Option<f32>>,
    #[serde(default)]
    temperature_2m_min: Vec<Option<f32>>,
    #[serde(default)]
    precipitation_probability_max: Vec<Option<u8>>,
}

/// The name part of a typed place ("Antwerp, Belgium" gives "Antwerp") and the rest.
pub(crate) fn split_place(city: &str) -> (&str, &str) {
    match city.split_once(',') {
        Some((name, rest)) => (name.trim(), rest.trim()),
        None => (city.trim(), ""),
    }
}

/// An RSS date (RFC 822 / 2822). chrono reads GMT, UT, Z and the US zones only; the
/// European names feeds also write ("CET", "CEST", "BST") are turned into offsets
/// first, and a weekday that does not match the date (a feed's own mistake) is dropped
/// instead of losing the date.
fn feed_date(s: &str) -> Option<DateTime<chrono::FixedOffset>> {
    let s = s.trim();
    if let Ok(d) = DateTime::parse_from_rfc2822(s) {
        return Some(d);
    }
    const ZONES: [(&str, &str); 10] = [
        ("UTC", "+0000"),
        ("CET", "+0100"),
        ("CEST", "+0200"),
        ("MET", "+0100"),
        ("MEST", "+0200"),
        ("WET", "+0000"),
        ("WEST", "+0100"),
        ("BST", "+0100"),
        ("EET", "+0200"),
        ("EEST", "+0300"),
    ];
    let mut t = s.to_owned();
    if let Some((head, zone)) = s.rsplit_once(' ')
        && let Some((_, off)) = ZONES.iter().find(|(n, _)| n.eq_ignore_ascii_case(zone))
    {
        t = format!("{head} {off}");
    }
    // "+01:00" written with a colon
    if let Some((head, zone)) = t.rsplit_once(' ')
        && zone.len() == 6
        && zone.as_bytes()[3] == b':'
        && matches!(zone.as_bytes()[0], b'+' | b'-')
    {
        t = format!("{head} {}", zone.replace(':', ""));
    }
    if let Ok(d) = DateTime::parse_from_rfc2822(&t) {
        return Some(d);
    }
    // a wrong weekday: read without it
    let bare = t.split_once(',').map_or(t.as_str(), |(_, rest)| rest).trim();
    DateTime::parse_from_rfc2822(bare).ok()
}

/// The result for `rest` (a country, state or country code typed after the comma) when
/// there is one, else the first result.
fn pick_place(results: Vec<GeoPlace>, rest: &str) -> Option<GeoPlace> {
    let rest = rest.to_lowercase();
    let at = if rest.is_empty() {
        None
    } else {
        // the exact country first: "Nigeria" contains "Niger", "Papua New Guinea"
        // contains "Guinea", and the shorter one could be the first result
        let country = |p: &GeoPlace| p.country.to_lowercase();
        // then a part after a comma that is the state or country code ("Paris, Texas")
        let parts: Vec<&str> = rest.split(',').map(str::trim).filter(|t| !t.is_empty()).collect();
        let named = |p: &GeoPlace| {
            [&p.admin1, &p.country_code, &p.country]
                .iter()
                .any(|f| !f.is_empty() && parts.iter().any(|t| f.to_lowercase() == *t))
        };
        results
            .iter()
            .position(|p| !p.country.is_empty() && country(p) == rest)
            .or_else(|| results.iter().position(named))
            .or_else(|| results.iter().position(|p| !p.country.is_empty() && rest.contains(&country(p))))
    };
    results.into_iter().nth(at.unwrap_or(0))
}

fn geocode(name: &str, count: u8) -> Result<Vec<GeoPlace>, String> {
    let geo: GeoResults = serde_json::from_str(&get(&format!(
        "https://geocoding-api.open-meteo.com/v1/search?name={}&count={count}&language=en&format=json",
        encode(name)
    ))?)
    .map_err(|e| format!("bad place answer: {e}"))?;
    Ok(geo.results)
}

/// Towns and cities matching what is typed so far, for the pick list. The geocoder matches
/// the name only, so the part after a comma is left out.
pub fn search_places(typed: &str) -> Result<Vec<GeoPlace>, String> {
    geocode(split_place(typed).0, 10)
}

/// The weather for `city`; `at` (latitude, longitude of a town picked from the search list)
/// skips the name lookup, so the forecast is for that very town and `city` is only its label.
pub fn fetch_weather(city: &str, at: Option<(f64, f64)>) -> Result<Weather, String> {
    let (place, lat, lon) = match at {
        Some((lat, lon)) => (city.trim().to_owned(), lat, lon),
        None => {
            // the geocoder matches the name only: ask for the name, pick by the part after
            // the comma
            let (name, rest) = split_place(city);
            let p = pick_place(geocode(name, if rest.is_empty() { 1 } else { 10 })?, rest)
                .ok_or_else(|| format!("no town or city called \"{}\" found", city.trim()))?;
            let place = if p.country.is_empty() { p.name } else { format!("{}, {}", p.name, p.country) };
            (place, p.latitude, p.longitude)
        }
    };
    let f = parse_forecast(&get(&format!(
        "https://api.open-meteo.com/v1/forecast?latitude={lat:.3}&longitude={lon:.3}\
         &current=temperature_2m,apparent_temperature,weather_code,wind_speed_10m,is_day\
         &daily=weather_code,temperature_2m_max,temperature_2m_min,precipitation_probability_max\
         &timezone=auto&forecast_days=4"
    ))?)?;
    Ok(weather_of(place, f))
}

fn parse_forecast(text: &str) -> Result<Forecast, String> {
    serde_json::from_str(text).map_err(|e| format!("bad weather answer: {e}"))
}

/// Missing figures of the current weather are NaN (temperatures, wind) or "unknown"
/// (sky; day assumed).
fn weather_of(place: String, f: Forecast) -> Weather {
    let d = &f.daily;
    let days = (0..d.time.len())
        .map(|i| Day {
            date: d.time[i],
            // a missing sky is "unknown", not code 0 ("Clear")
            code: d.weather_code.get(i).copied().flatten().unwrap_or(u8::MAX),
            max: d.temperature_2m_max.get(i).copied().flatten().unwrap_or(f32::NAN),
            min: d.temperature_2m_min.get(i).copied().flatten().unwrap_or(f32::NAN),
            rain: d.precipitation_probability_max.get(i).copied().flatten(),
        })
        .collect();
    Weather {
        place,
        temp: f.current.temperature_2m.unwrap_or(f32::NAN),
        feels: f.current.apparent_temperature.unwrap_or(f32::NAN),
        wind: f.current.wind_speed_10m.unwrap_or(f32::NAN),
        code: f.current.weather_code.unwrap_or(u8::MAX),
        is_day: f.current.is_day.is_none_or(|x| x == 1),
        utc_offset: f.utc_offset_seconds,
        days,
    }
}

/// What the sky looks like, for the icon.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sky {
    Clear,
    FewClouds,
    Cloudy,
    Fog,
    Drizzle,
    Rain,
    Snow,
    Thunder,
    Unknown,
}

/// Icon kind and words for a WMO weather code.
pub fn describe(code: u8) -> (Sky, &'static str) {
    match code {
        0 => (Sky::Clear, "Clear"),
        1 => (Sky::FewClouds, "Mostly clear"),
        2 => (Sky::FewClouds, "Partly cloudy"),
        3 => (Sky::Cloudy, "Cloudy"),
        45 | 48 => (Sky::Fog, "Fog"),
        51 | 53 | 55 => (Sky::Drizzle, "Drizzle"),
        56 | 57 => (Sky::Drizzle, "Freezing drizzle"),
        61 => (Sky::Rain, "Light rain"),
        63 => (Sky::Rain, "Rain"),
        65 => (Sky::Rain, "Heavy rain"),
        66 | 67 => (Sky::Rain, "Freezing rain"),
        71 => (Sky::Snow, "Light snow"),
        73 => (Sky::Snow, "Snow"),
        75 => (Sky::Snow, "Heavy snow"),
        77 => (Sky::Snow, "Snow grains"),
        80 => (Sky::Drizzle, "Light showers"),
        81 => (Sky::Rain, "Showers"),
        82 => (Sky::Rain, "Heavy showers"),
        85 | 86 => (Sky::Snow, "Snow showers"),
        95 => (Sky::Thunder, "Thunderstorm"),
        96 | 99 => (Sky::Thunder, "Thunderstorm, hail"),
        _ => (Sky::Unknown, "Unknown"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capped_feed_is_asked_again_soon_after_a_failure() {
        let every = Duration::from_secs(15);
        // 6 failures in a row: half an hour by the doubling, a minute when capped
        assert_eq!(wait_for(true, 6, every, Duration::MAX).as_secs(), 1800);
        assert_eq!(wait_for(true, 6, every, Duration::from_secs(60)).as_secs(), 60);
        // no failure: the normal period, whatever the cap
        assert_eq!(wait_for(false, 6, every, Duration::from_secs(60)), every);
    }

    #[test]
    fn a_failing_feed_is_asked_less_and_less_often() {
        let w: Vec<u64> = (1..=8).map(|n| retry_wait(n).as_secs()).collect();
        assert_eq!(w, [120, 240, 480, 960, 1800, 1800, 1800, 1800]);
        assert_eq!(retry_wait(0).as_secs(), 120);
        assert_eq!(retry_wait(u32::MAX).as_secs(), 1800);
    }

    #[test]
    fn the_cities_today_follows_its_offset() {
        let mut w = weather_of("Tokyo".into(), Forecast {
            utc_offset_seconds: Some(9 * 3600),
            current: serde_json::from_str("{}").unwrap(),
            daily: serde_json::from_str(r#"{"time":[]}"#).unwrap(),
        });
        let pc = chrono::NaiveDate::from_ymd_opt(2000, 1, 1).unwrap();
        let tokyo = || chrono::Utc::now().checked_add_signed(chrono::Duration::hours(9)).unwrap().date_naive();
        // read on both sides: Tokyo's midnight can fall between the two clock reads
        let before = tokyo();
        let got = w.city_today(pc);
        assert!(got == before || got == tokyo(), "{got} vs {before}");
        w.utc_offset = None;
        assert_eq!(w.city_today(pc), pc);
    }

    #[test]
    fn feed_dates_in_european_zones() {
        let utc = |s: &str| feed_date(s).map(|d| d.with_timezone(&chrono::Utc).to_rfc3339());
        assert_eq!(utc("Mon, 30 Nov 2026 10:00:00 GMT").as_deref(), Some("2026-11-30T10:00:00+00:00"));
        assert_eq!(utc("Mon, 30 Nov 2026 10:00:00 CET").as_deref(), Some("2026-11-30T09:00:00+00:00"));
        assert_eq!(utc("Mon, 1 Jun 2026 10:00:00 cest").as_deref(), Some("2026-06-01T08:00:00+00:00"));
        assert_eq!(utc("Mon, 30 Nov 2026 10:00:00 +01:00").as_deref(), Some("2026-11-30T09:00:00+00:00"));
        // the feed's weekday is wrong (30 Nov 2026 is a Monday)
        assert_eq!(utc("Sun, 30 Nov 2026 10:00:00 GMT").as_deref(), Some("2026-11-30T10:00:00+00:00"));
        assert_eq!(utc("not a date"), None);
        assert_eq!(utc("Mon, 30 Nov 2026 10:00:00 XYZ"), None);
        assert_eq!(utc("Mon, 30 Nov 2026 10:00:00 UTC").as_deref(), Some("2026-11-30T10:00:00+00:00"));
        assert_eq!(utc("Mon, 1 Jun 2026 10:00:00 EEST").as_deref(), Some("2026-06-01T07:00:00+00:00"));
    }

    #[test]
    fn a_place_with_a_country_after_the_comma() {
        assert_eq!(split_place(" Antwerp , Belgium "), ("Antwerp", "Belgium"));
        assert_eq!(split_place("Gent"), ("Gent", ""));
        let place = |n: &str, c: &str| GeoPlace { name: n.into(), latitude: 0.0, longitude: 0.0, country: c.into(), admin1: String::new(), country_code: String::new() };
        let r = vec![place("Paris", "United States"), place("Paris", "France")];
        assert_eq!(pick_place(r, "france").unwrap().country, "France");
        let r = vec![place("Paris", "United States"), place("Paris", "France")];
        assert_eq!(pick_place(r, "").unwrap().country, "United States");
        let r = vec![place("Paris", "United States")];
        assert_eq!(pick_place(r, "Narnia").unwrap().country, "United States");
        // the exact country before one whose name is inside the typed one
        let r = vec![place("Kano", "Niger"), place("Kano", "Nigeria")];
        assert_eq!(pick_place(r, "Nigeria").unwrap().country, "Nigeria");
        let r = vec![place("X", "Guinea"), place("X", "Papua New Guinea")];
        assert_eq!(pick_place(r, "papua new guinea").unwrap().country, "Papua New Guinea");
        // still: a longer text with the country in it
        let r = vec![place("Paris", "United States"), place("Paris", "France")];
        assert_eq!(pick_place(r, "Île-de-France, France").unwrap().country, "France");
        // a state or a country code after the comma
        let at = |c: &str, a: &str, cc: &str| GeoPlace { admin1: a.into(), country_code: cc.into(), ..place("Paris", c) };
        let r = vec![at("France", "Île-de-France", "FR"), at("United States", "Texas", "US")];
        assert_eq!(pick_place(r, "Texas").unwrap().admin1, "Texas");
        let r = vec![at("United States", "Oregon", "US"), at("United States", "Maine", "US")];
        assert_eq!(pick_place(r, "maine, usa").unwrap().admin1, "Maine");
        let r = vec![at("France", "Île-de-France", "FR"), at("United States", "Texas", "US")];
        assert_eq!(pick_place(r, "us").unwrap().country_code, "US");
        // the pick list's label: empty parts and a state named like the town left out
        assert_eq!(at("United States", "Texas", "US").label(), "Paris, Texas, United States");
        assert_eq!(at("", "", "").label(), "Paris");
        assert_eq!(GeoPlace { admin1: "Brussels".into(), ..place("Brussels", "Belgium") }.label(), "Brussels, Belgium");
    }

    #[test]
    fn rss_strips_source_and_limits() {
        let xml = r#"<rss><channel>
            <item><title>Big news - Paper A</title><link>https://a</link>
              <pubDate>Thu, 26 Nov 2026 18:00:00 GMT</pubDate><source url="x">Paper A</source></item>
            <item><title>Other - thing - Paper B</title><link>https://b</link><source>Paper B</source></item>
            <item><title>Third</title><link>https://c</link></item>
        </channel></rss>"#;
        let h = parse_rss(xml, 2).unwrap();
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].title, "Big news");
        assert_eq!(h[0].source, "Paper A");
        assert!(h[0].published.is_some());
        assert_eq!(h[1].title, "Other - thing");
        assert!(h[1].published.is_none());
        let bad = r#"<rss><channel><item><title>x</title><link>file:///etc/passwd</link></item>
            <item><title>y</title><link>HTTPS://ok</link></item></channel></rss>"#;
        let h = parse_rss(bad, 5).unwrap();
        assert_eq!((h[0].link.as_str(), h[1].link.as_str()), ("", "HTTPS://ok"));
    }

    #[test]
    fn rss_title_with_a_comment_or_cdata_is_whole() {
        let xml = "<rss><channel><item><title>Rain <!-- x --> in <![CDATA[Gent & Brugge]]> - VRT</title>\
                   <source>VRT</source><link>https://x.be/a</link></item></channel></rss>";
        let h = parse_rss(xml, 5).unwrap();
        assert_eq!(h[0].title, "Rain  in Gent & Brugge");
    }

    #[test]
    fn rss_errors() {
        assert!(parse_rss("<rss><channel></channel></rss>", 5).is_err());
        assert!(parse_rss("not xml", 5).is_err());
    }

    #[test]
    fn http_errors_keep_the_servers_words() {
        assert_eq!(
            http_error(429, "Too Many Requests", r#"{"errorCode":105,"error":"Your IP or API key has been banned for not respecting the rate limit."}"#),
            "HTTP 429: Your IP or API key has been banned for not respecting the rate limit."
        );
        assert_eq!(http_error(400, "Bad Request", r#"{"error":true,"reason":"Latitude must be in range"}"#), "HTTP 400: Latitude must be in range");
        assert_eq!(http_error(503, "Service Unavailable", "<html>down</html>"), "HTTP 503 Service Unavailable");
        assert_eq!(http_error(599, "", ""), "HTTP 599");
    }

    #[test]
    fn weather_with_a_missing_figure_still_reads() {
        let f = parse_forecast(
            r#"{"current":{"temperature_2m":4.5,"apparent_temperature":null,"weather_code":null,"wind_speed_10m":12.0},
                "daily":{"time":["2026-11-28","2026-11-29"],"weather_code":[3,null],"temperature_2m_max":[6.0,null],"temperature_2m_min":[1.0,2.0],
                "precipitation_probability_max":[null,10]}}"#,
        )
        .unwrap();
        let w = weather_of("Gent".into(), f);
        assert_eq!(w.temp, 4.5);
        assert!(w.feels.is_nan());
        assert_eq!((w.wind, w.is_day, describe(w.code).0), (12.0, true, Sky::Unknown));
        assert_eq!(w.days.len(), 2);
        // a null in the daily figures: that figure only is missing
        assert!(w.days[1].max.is_nan());
        assert_eq!((w.days[1].min, w.days[1].rain, describe(w.days[1].code).0), (2.0, Some(10), Sky::Unknown));
        assert_eq!(w.days[0].code, 3);
        // a missing rain chance stays missing: "rain –", not "rain 0%"
        assert_eq!(w.days[0].rain, None);
    }

    #[test]
    fn encodes_city() {
        assert_eq!(encode(" Sint-Niklaas "), "Sint-Niklaas");
        assert_eq!(encode("Liège"), "Li%C3%A8ge");
        assert_eq!(encode("a b&c"), "a%20b%26c");
    }

    #[test]
    fn editions_resolve() {
        assert_eq!(edition("BE:nl").unwrap().hl, "nl");
        assert!(edition("XX:yy").is_none());
        let mut codes: Vec<_> = EDITIONS.iter().map(|e| e.code).collect();
        codes.sort();
        codes.dedup();
        assert_eq!(codes.len(), EDITIONS.len());
    }
}
