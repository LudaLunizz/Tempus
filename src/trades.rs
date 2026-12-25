// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Trades: the live BTC price from an exchange's public market data (see `exchanges`),
//! and the user's own trade log
//! with the follow-up of the portfolio (holdings, average buy price, realised and open
//! result, worth over time).
//!
//! Only the market name goes to the exchange: no account, no API key, no orders. The
//! trades are typed in by hand (or read from an exchange's export) and saved in `portfolio.json` next to the other data, encrypted
//! like the rest. Results use the average-cost method: a sell takes its share of the
//! average buy price (fees included) as its cost.

#![forbid(unsafe_code)]

use crate::feeds::Feed;
use crate::store;
use crate::theme;
use chrono::{DateTime, Local, NaiveDate, NaiveTime, Timelike as _, Utc};
use eframe::egui::{self, Align2, Color32, FontId, RichText, Sense, Stroke};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// The fee of a market sell when none is set, in percent: a common taker fee in the
/// lowest volume tier (set your exchange's on the Settings page).
pub const DEFAULT_FEE_PCT: f32 = 0.5;
/// How often the price is asked while it is on screen.
const PRICE_EVERY: Duration = Duration::from_secs(15);
/// After a failed price fetch it is asked again within a minute, not after the feeds'
/// backoff (up to half an hour): an armed alert must not stay blind that long.
const PRICE_RETRY_MAX: Duration = Duration::from_secs(60);

const UP: Color32 = theme::ENTRY;
const DOWN: Color32 = theme::OVERDUE;
/// Sells on the charts and in the log (orange is the follow-up's result line).
const SELL: Color32 = Color32::from_rgb(236, 132, 206);

// ---------------------------------------------------------------- the price

pub use crate::exchanges::{Candle, Exchange, Iv, Quote, Ticker};

thread_local! {
    /// The currency figures are shown in: the trade log's (set by the page every frame,
    /// on the UI thread). Per thread, so a test that sets USD cannot change another's "€".
    static CURRENCY: std::cell::Cell<Quote> = const { std::cell::Cell::new(Quote::Eur) };
}

pub fn set_currency(q: Quote) {
    CURRENCY.with(|c| c.set(q));
}

pub fn currency() -> Quote {
    CURRENCY.with(std::cell::Cell::get)
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// What the price chart on the portfolio page covers.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Range {
    Day,
    #[default]
    Week,
    Month,
    Year,
    All,
}

impl Range {
    pub const ALL: [Range; 5] = [Range::Day, Range::Week, Range::Month, Range::Year, Range::All];

    pub fn label(self) -> &'static str {
        match self {
            Range::Day => "24 h",
            Range::Week => "7 days",
            Range::Month => "30 days",
            Range::Year => "1 year",
            Range::All => "Since my first trade",
        }
    }

    /// Candle interval and how many; `None` for the daily prices since the first trade.
    fn query(self) -> Option<(Iv, usize)> {
        match self {
            Range::Day => Some((Iv::M15, 96)),
            Range::Week => Some((Iv::H1, 168)),
            Range::Month => Some((Iv::H4, 180)),
            Range::Year => Some((Iv::D1, 365)),
            Range::All => None,
        }
    }

    fn every(self) -> Duration {
        match self {
            Range::Day | Range::Week => Duration::from_secs(60),
            Range::Month => Duration::from_secs(5 * 60),
            Range::Year | Range::All => Duration::from_secs(30 * 60),
        }
    }

    fn intraday(self) -> bool {
        matches!(self, Range::Day | Range::Week | Range::Month)
    }
}

// ---------------------------------------------------------------- the trade log

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Side {
    #[default]
    Buy,
    Sell,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Trade {
    pub id: u64,
    pub date: NaiveDate,
    /// "HH:MM", "HH:MM:SS" (imported from an export) or empty.
    #[serde(default)]
    pub time: String,
    pub side: Side,
    /// BTC bought or sold.
    pub amount: f64,
    /// Per BTC, in the log's currency.
    pub price: f64,
    /// Fees paid for this trade, in the log's currency.
    #[serde(default)]
    pub fee: f64,
    #[serde(default)]
    pub note: String,
    /// The exchange's trade or transaction id, for trades read from its export (empty when
    /// typed in).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ext_id: String,
}

impl Trade {
    pub fn total(&self) -> f64 {
        self.amount * self.price
    }

    /// Order within a day: by clock time; a trade without a time counts as early
    /// when it is a buy and as late when it is a sell, so an untimed sell never runs
    /// before the buy it sells from.
    pub(crate) fn key(&self) -> (NaiveDate, bool, (u8, u32, u32, String), u64) {
        let late = self.time.trim().is_empty() && self.side == Side::Sell;
        let (class, minute, text) = store::time_key(&self.time);
        // within the minute: by the seconds; a time without them ("10:05", typed) could
        // be any second of it, so a buy counts as its start and a sell as its end
        let sub = seconds_of(&self.time).unwrap_or(if self.side == Side::Sell { 60_000 } else { 0 });
        (self.date, late, (class, minute, sub, text), self.id)
    }
}

/// Milliseconds into the minute of "HH:MM:SS" / "HH:MM:SS.fff"; None without seconds.
fn seconds_of(t: &str) -> Option<u32> {
    let mut parts = t.trim().splitn(3, ':');
    let (_, _, sec) = (parts.next()?, parts.next()?, parts.next()?);
    let sec = sec.trim().replace(',', ".");
    let digits: String = sec.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let v: f64 = digits.parse().ok()?;
    (v.is_finite() && (0.0..61.0).contains(&v)).then_some((v * 1000.0) as u32)
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Book {
    pub version: u32,
    // read trade by trade: one trade this build cannot read (a 2026-02-30 from a hand
    // edit, a value a newer build wrote) is left out, not the whole log
    #[serde(deserialize_with = "store::lenient_list")]
    pub trades: Vec<Trade>,
    pub next_id: u64,
    #[serde(deserialize_with = "store::lenient_list")]
    pub alerts: Vec<Alert>,
    pub next_alert: u64,
    /// Where the price comes from.
    pub source: Exchange,
    /// The currency of the log: prices, fees and the price source's market.
    pub currency: Quote,
}

impl Book {
    /// The source asked: the picked one, or one with a market in the log's currency.
    pub fn price_source(&self) -> Exchange {
        self.source.fallback(self.currency)
    }

    /// Feed keys start with this: a change of source or currency fetches anew.
    fn feed_key(&self) -> String {
        format!("{:?}-{:?}", self.price_source(), self.currency)
    }
}

/// A price alert: fires once when the price crosses `target` in its direction, then stays
/// on the card as fired until it is set again or removed.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Alert {
    pub id: u64,
    pub target: f64,
    /// Fires when the price rises to the target (else when it falls to it); set from the
    /// price when the alert was made.
    pub above: bool,
    /// The price when the alert was made.
    pub set_at: f64,
    #[serde(default)]
    pub fired_at: Option<DateTime<Local>>,
    #[serde(default)]
    pub fired_price: Option<f64>,
}

impl Alert {
    pub fn new(id: u64, target: f64, now: f64) -> Self {
        Self { id, target, above: target > now, set_at: now, fired_at: None, fired_price: None }
    }

    pub fn armed(&self) -> bool {
        self.fired_at.is_none()
    }

    /// The price has reached the target in the alert's direction.
    pub fn hit(&self, price: f64) -> bool {
        self.armed() && if self.above { price >= self.target } else { price <= self.target }
    }

    pub fn describe(&self) -> String {
        format!("{} {}", if self.above { "above" } else { "below" }, money0(self.target))
    }
}

/// The target typed for an alert: a price ("60000", "60.000", "€ 60,000") or a move from
/// the current price ("+5%", "-3 %", "5%" = up).
pub fn parse_alert(s: &str, now: Option<f64>) -> Result<f64, String> {
    let t = s.trim();
    if let Some(p) = t.strip_suffix('%') {
        let p = p.trim();
        let (neg, num) = match p.strip_prefix(['-', '−']) {
            Some(r) => (true, r),
            None => (false, p.strip_prefix('+').unwrap_or(p)),
        };
        let pct = parse_num(num).filter(|x| *x > 0.0).ok_or("A move like +5% or -3%")?;
        if neg && pct >= 100.0 {
            return Err("The price cannot fall 100 % or more".into());
        }
        let now = now.ok_or("No price yet to count the percentage from")?;
        let target = now * (1.0 + if neg { -pct } else { pct } / 100.0);
        let target = (target * 100.0).round() / 100.0; // whole cents
        // "1e306%" overflows: infinity is saved as null and portfolio.json no longer loads
        if !target.is_finite() {
            return Err("That move is too large".into());
        }
        // "-99.9999%" rounds to € 0.00: an alert below that can never fire
        if target <= 0.0 {
            return Err("That move leaves no price".into());
        }
        // a tiny move rounds to the price now and would fire at once
        if (target - now).abs() < 0.5 {
            return Err("That is the price now".into());
        }
        return Ok(target);
    }
    let v = parse_price(t).filter(|x| *x > 0.0).ok_or("A price, or a move like +5%")?;
    if now.is_some_and(|n| (v - n).abs() < 0.5) {
        return Err("That is the price now".into());
    }
    Ok(v)
}

impl Book {
    pub fn sorted(&self) -> Vec<&Trade> {
        let mut v: Vec<&Trade> = self.trades.iter().collect();
        v.sort_by_key(|t| t.key());
        v
    }

    fn new_id(&mut self) -> u64 {
        self.sync_next_id();
        self.take_id()
    }

    /// `next_id` past every id in the log (a log put back from a backup, edited by hand).
    fn sync_next_id(&mut self) {
        let max = self.trades.iter().map(|t| t.id).max().unwrap_or(0);
        self.next_id = self.next_id.max(max.saturating_add(1)).max(1);
    }

    /// The next id, without looking through the log: only right after [`Self::sync_next_id`]
    /// and ids handed out by this.
    fn take_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    /// Start of the day before the first trade (ms, UTC): where the history begins.
    fn first_ms(&self) -> Option<i64> {
        let d = self.trades.iter().map(|t| t.date).min()?.pred_opt()?;
        Some(d.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis())
    }
}

/// The portfolio after a run of trades (average-cost method).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Summary {
    /// BTC held now.
    pub qty: f64,
    /// What the BTC held now cost, fees included.
    pub cost: f64,
    /// Result of the sells: what they brought minus their share of the cost.
    pub realised: f64,
    pub fees: f64,
    /// Spent on buys, fees included.
    pub spent: f64,
    /// Received from sells, after fees.
    pub received: f64,
    pub buys: usize,
    pub sells: usize,
    /// A sell was bigger than what was held: a buy is missing from the log.
    pub oversold: bool,
}

/// The most BTC there will ever be, and a price per BTC no typo should pass.
pub(crate) const MAX_BTC: f64 = 21_000_000.0;
pub(crate) const MAX_PRICE: f64 = 1e9;

/// Less than this is rounding dust, not a holding: half a satoshi, what a BTC amount
/// shown to 8 decimals can be off by.
const DUST: f64 = 5e-9;

impl Summary {
    pub fn add(&mut self, t: &Trade) {
        self.fees += t.fee;
        match t.side {
            Side::Buy => {
                self.qty += t.amount;
                self.cost += t.total() + t.fee;
                self.spent += t.total() + t.fee;
                self.buys += 1;
            }
            Side::Sell => {
                let proceeds = t.total() - t.fee;
                let from_held = t.amount.min(self.qty);
                if t.amount > self.qty + DUST {
                    self.oversold = true;
                }
                // the part sold that was never bought has no cost: it all counts as result
                let basis = if self.qty > DUST { self.cost * from_held / self.qty } else { 0.0 };
                self.realised += proceeds - basis;
                self.received += proceeds;
                self.cost -= basis;
                self.qty -= from_held;
                if self.qty < DUST {
                    self.qty = 0.0;
                    self.cost = 0.0;
                }
                self.sells += 1;
            }
        }
    }

    pub fn of<'a>(trades: impl IntoIterator<Item = &'a Trade>) -> Self {
        let mut s = Self::default();
        for t in trades {
            s.add(t);
        }
        s
    }

    /// Average buy price of what is held, fees included.
    pub fn avg(&self) -> Option<f64> {
        (self.qty > DUST).then_some(self.cost / self.qty)
    }

    /// What selling everything now would bring, after the sell fee.
    pub fn net_worth(&self, price: f64, fee_pct: f64) -> f64 {
        self.qty * price * (1.0 - fee_pct / 100.0)
    }

    /// Result on what is held, if it were sold now.
    pub fn open_result(&self, price: f64, fee_pct: f64) -> f64 {
        self.net_worth(price, fee_pct) - self.cost
    }

    pub fn total_result(&self, price: f64, fee_pct: f64) -> f64 {
        self.realised + self.open_result(price, fee_pct)
    }
}

/// One day of the portfolio's follow-up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub t: i64,
    /// Worth of the BTC held at that day's close (before a sell fee).
    pub worth: f64,
    /// What the BTC held then cost.
    pub cost: f64,
    /// Result of the sells up to then.
    pub realised: f64,
}

/// The portfolio at the close of every daily candle, from the day of the first trade.
/// Daily candles start at 00:00 UTC; a trade counts from its own (local) date on.
pub fn history(sorted: &[&Trade], days: &[Candle]) -> Vec<Point> {
    history_on(sorted, days, Local::now().date_naive(), Utc::now().date_naive())
}

/// [`history`] on a given local and UTC day. East of UTC, between local and UTC midnight
/// the newest candle is still yesterday's UTC day: today's trades go into that running
/// candle, so the follow-up counts them as the summary does.
fn history_on(sorted: &[&Trade], days: &[Candle], local_today: NaiveDate, utc_today: NaiveDate) -> Vec<Point> {
    let mut out = Vec::new();
    let mut s = Summary::default();
    let mut next = 0;
    for c in days {
        let Some(day) = DateTime::<Utc>::from_timestamp_millis(c.t).map(|d| d.date_naive()) else {
            continue;
        };
        while next < sorted.len() && sorted[next].date <= day {
            s.add(sorted[next]);
            next += 1;
        }
        if next == 0 {
            continue; // before the first trade
        }
        out.push(Point { t: c.t, worth: s.qty * c.close, cost: s.cost, realised: s.realised });
    }
    let running = days.last().and_then(|c| DateTime::<Utc>::from_timestamp_millis(c.t)).map(|d| d.date_naive());
    if running == Some(utc_today) && next < sorted.len() && sorted[next].date <= local_today {
        while next < sorted.len() && sorted[next].date <= local_today {
            s.add(sorted[next]);
            next += 1;
        }
        let c = days.last().expect("checked above");
        let p = Point { t: c.t, worth: s.qty * c.close, cost: s.cost, realised: s.realised };
        // replaced when the candle had a point already, else (the first trade) added
        match out.last_mut() {
            Some(last) if last.t == c.t => *last = p,
            _ => out.push(p),
        }
    }
    out
}

/// The follow-up point of a trade's day: that day's close, or the last one before it
/// (a trade made today, before the exchange's daily candle for today).
fn trade_point(hist: &[Point], date: NaiveDate) -> Option<&Point> {
    let day = |p: &Point| DateTime::<Utc>::from_timestamp_millis(p.t).map(|d| d.date_naive());
    // `hist` runs oldest first: a binary search
    let n = hist.partition_point(|p| day(p).is_some_and(|d| d <= date));
    hist.get(n.checked_sub(1)?)
}

// ---------------------------------------------------------------- numbers

/// A BTC amount as typed. "1,234" is 1.234 BTC here, not 1234: a thousands comma in a
/// bitcoin amount is far less likely than a decimal comma (Belgian keyboards), and 1234
/// BTC would be a silent mistake of a thousand times. A comma between thousands needs a
/// second one ("1,234,567") or a point ("1,234.5").
pub fn parse_btc(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.matches(',').count() == 1 && !t.contains('.') {
        return parse_num(&t.replace(',', "."));
    }
    parse_num(t)
}

/// The characters of a typed number that matter: no spaces, no "€", "EUR" before or after
/// ("50 EUR"), no apostrophe grouping (' or the typographic one) and no underscore.
fn number_text(s: &str) -> String {
    let t: String = s.chars().filter(|c| !c.is_whitespace() && !matches!(c, '€' | '$' | '\'' | '\u{2019}' | '_')).collect();
    let lower = t.to_ascii_lowercase();
    let cut = |n: usize, front: bool| if front { t[n..].to_owned() } else { t[..t.len() - n].to_owned() };
    // the code of either log's currency, before or after ("50 USD")
    if lower.starts_with("eur") || lower.starts_with("usd") {
        cut(3, true)
    } else if lower.ends_with("eur") || lower.ends_with("usd") {
        cut(3, false)
    } else {
        t
    }
}

/// A number as people type it: "55942", "55,942.10", "55.942,10", "0,0123", "€ 100".
/// A single comma is a decimal comma, unless it is followed by exactly three digits
/// after a non-zero whole part ("55,942" = 55942, "0,123" = 0.123).
pub fn parse_num(s: &str) -> Option<f64> {
    let t = number_text(s);
    if t.is_empty() {
        return None;
    }
    // Groups must be real groups: a first one of 1-3 digits, then exactly three ("0,5,5"
    // and "1,5.5" are no number).
    let norm = match (t.rfind('.'), t.rfind(',')) {
        (Some(d), Some(c)) if c > d => {
            if !grouped_by(&t[..c], '.') {
                return None;
            }
            t.replace('.', "").replace(',', ".")
        }
        (Some(d), Some(_)) => {
            if !grouped_by(&t[..d], ',') {
                return None;
            }
            t.replace(',', "")
        }
        (None, Some(c)) => {
            let whole = &t[..c];
            let frac = &t[c + 1..];
            if t.matches(',').count() > 1 {
                if !grouped_by(&t, ',') {
                    return None;
                }
                t.replace(',', "")
            } else {
                let thousands = frac.len() == 3 && whole.trim_start_matches('0').chars().any(|ch| ch.is_ascii_digit());
                if thousands { t.replace(',', "") } else { t.replace(',', ".") }
            }
        }
        _ => t,
    };
    norm.parse::<f64>().ok().filter(|x| x.is_finite() && *x >= 0.0)
}

/// Digits in groups split by `sep`: a first group of 1-3 digits, every other exactly
/// three ("1,234,567"). No separator at all counts too (a bare number).
fn grouped_by(int: &str, sep: char) -> bool {
    let mut groups = int.split(sep);
    let head = groups.next().unwrap_or("");
    (1..=3).contains(&head.len())
        && head.bytes().all(|b| b.is_ascii_digit())
        && groups.all(|g| g.len() == 3 && g.bytes().all(|b| b.is_ascii_digit()))
}

/// A price: like [`parse_num`], but dots that group thousands ("60.000",
/// "1.234.567") are read as grouping, the way prices are written in Belgium.
/// Only for prices: an amount like "1.500" BTC stays 1.5.
pub fn parse_price(s: &str) -> Option<f64> {
    let t = number_text(s);
    if dot_grouped(&t) {
        // finite, as `parse_num`: a pasted run of ".000" groups overflows to infinity,
        // saved as null, and the whole log then fails to load
        return t.replace('.', "").parse::<f64>().ok().filter(|x| x.is_finite());
    }
    parse_num(&t)
}

/// A price for the edit field that reads back the same: "123.456" would be taken as
/// Belgian grouping (123456) by `parse_price`, so such a price gets a trailing zero.
fn price_field(p: f64) -> String {
    let mut s = format!("{p}");
    if dot_grouped(&s) {
        s.push('0');
    }
    s
}

/// Only digits in groups of three after dots, and no leading zero: "60.000", "1.234.567".
fn dot_grouped(t: &str) -> bool {
    let mut groups = t.split('.');
    let head = groups.next().unwrap_or("");
    let rest: Vec<&str> = groups.collect();
    !rest.is_empty()
        && (1..=3).contains(&head.len())
        && head.bytes().all(|b| b.is_ascii_digit())
        && head.trim_start_matches('0').len() == head.len()
        && rest.iter().all(|g| g.len() == 3 && g.bytes().all(|b| b.is_ascii_digit()))
}

/// A number written with a decimal comma for sure (the file's numbers use one, see
/// `import`): dots group thousands, the comma is the decimal point ("55.942,10").
/// A cell that plainly uses a decimal dot all the same is read that way: a dot after
/// the last comma ("52,000.50"), or a dot without a comma that is no clean grouping of
/// thousands ("0.5"; "1.234.567" stays grouping).
pub fn parse_num_comma(s: &str) -> Option<f64> {
    let t = number_text(s);
    if t.is_empty() {
        return None;
    }
    let norm = match (t.rfind('.'), t.rfind(',')) {
        (Some(d), Some(c)) if d > c => t.replace(',', ""),
        (Some(_), None) if !dot_grouped(&t) => t,
        _ => t.replace('.', "").replace(',', "."),
    };
    norm.parse::<f64>().ok().filter(|x| x.is_finite() && *x >= 0.0)
}

/// "12,345.67"
fn grouped(x: f64, decimals: usize) -> String {
    let s = format!("{:.*}", decimals, x.abs());
    let (int, frac) = s.split_once('.').map_or((s.as_str(), ""), |(a, b)| (a, b));
    let mut out = String::new();
    for (i, ch) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if !frac.is_empty() {
        out.push('.');
        out.push_str(frac);
    }
    out
}

/// "€ 55,942.00", "−$ 3.10": in the log's currency.
pub fn money(x: f64) -> String {
    money_in(currency(), x)
}

fn money_in(q: Quote, x: f64) -> String {
    // a value that is no number (a division by nothing somewhere): a dash, not "€ NaN"
    if !x.is_finite() {
        return "–".into();
    }
    let neg = x < 0.0 && grouped(x, 2) != "0.00";
    format!("{}{} {}", if neg { "−" } else { "" }, q.symbol(), grouped(x, 2))
}

/// "+€ 3.10" / "−€ 3.10"
pub fn money_signed(x: f64) -> String {
    let c = currency().symbol();
    if !x.is_finite() {
        return "–".into();
    }
    if grouped(x, 2) == "0.00" {
        return format!("{c} 0.00");
    }
    format!("{}{c} {}", if x < 0.0 { "−" } else { "+" }, grouped(x, 2))
}

/// Whole units for prices: "€ 55,942", "−$ 300"
pub fn money0(x: f64) -> String {
    let c = currency().symbol();
    if !x.is_finite() {
        return "–".into();
    }
    let neg = x < 0.0 && grouped(x, 0) != "0";
    format!("{}{c} {}", if neg { "−" } else { "" }, grouped(x, 0))
}

pub fn pct_signed(x: f64) -> String {
    if !x.is_finite() {
        return "–".into();
    }
    if x.abs() < 0.005 {
        return "0.00 %".into();
    }
    format!("{}{:.2} %", if x < 0.0 { "−" } else { "+" }, x.abs())
}

/// BTC with up to 8 decimals, trailing zeros dropped: "0.0123"
pub fn btc(x: f64) -> String {
    if !x.is_finite() {
        return "–".into();
    }
    let s = format!("{x:.8}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "-0" { "0".into() } else { s.to_owned() }
}

/// The colour of a result as it is shown (2 decimals): what reads "€ 0.00" or
/// "0.00 %" is never red or green.
fn tone(x: f64) -> Color32 {
    if format!("{:.2}", x.abs()) == "0.00" {
        theme::MUTED
    } else if x > 0.0 {
        UP
    } else {
        DOWN
    }
}

fn parse_time(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        return Some(String::new());
    }
    // store::time_key sorts "10H30" too: take the same spellings here
    let mut t2 = t.replace(['.', 'h', 'H', 'u', 'U'], ":");
    // a bare hour ("9", "9u", "9h") is that hour sharp, as the time sort reads it
    if t2.ends_with(':') {
        t2.pop();
    }
    if !t2.contains(':') && (1..=2).contains(&t2.len()) && t2.bytes().all(|c| c.is_ascii_digit()) {
        t2.push_str(":00");
    }
    // minutes and seconds take two digits: "9.5" is no 09:05
    if t2.split(':').skip(1).any(|p| p.len() != 2 || !p.bytes().all(|c| c.is_ascii_digit())) {
        return None;
    }
    // seconds (an imported trade has them) are kept: they order trades within a minute
    NaiveTime::parse_from_str(&t2, "%H:%M:%S")
        .ok()
        // chrono reads a leap second "23:59:60": no trade time
        .filter(|x| x.nanosecond() < 1_000_000_000)
        .map(|x| x.format("%H:%M:%S").to_string())
        .or_else(|| NaiveTime::parse_from_str(&t2, "%H:%M").ok().map(|x| x.format("%H:%M").to_string()))
}

/// A trade's time: "HH:MM:SS" (imported) or "HH:MM" (typed, older logs).
fn trade_time(s: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(s, "%H:%M:%S").or_else(|_| NaiveTime::parse_from_str(s, "%H:%M")).ok()
}

fn local(ms: f64) -> Option<DateTime<Local>> {
    DateTime::<Utc>::from_timestamp_millis(ms as i64).map(|d| d.with_timezone(&Local))
}

/// The day of a daily close. Daily candles start at 00:00 UTC and `history` puts them on
/// their UTC day: a local date would be a day early west of UTC.
fn utc_day(ms: f64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms as i64).map_or(String::new(), |d| d.date_naive().format("%-d %b %Y").to_string())
}

/// A desktop notification for a fired alert (no sound: the alert stays on the card too).
fn notify(a: &Alert, price: f64, open: bool, src: &str) {
    let (title, body) = if open {
        (
            format!("Bitcoin {} {}", if a.above { "rose above" } else { "fell below" }, money0(a.target)),
            format!("{src} is at {} (alert set at {}).", money0(price), money0(a.set_at)),
        )
    } else {
        ("Price alert".to_owned(), "An alert on the Trades card fired.".to_owned())
    };
    let r = store::spawn_reaped(
        std::process::Command::new("notify-send").env_remove("TEMPUS_KEY_HEX")
            .args(["--app-name=Tempus", "--icon=tempus", "--hint=boolean:suppress-sound:true"])
            .arg(title)
            .arg(body),
    );
    if let Err(e) = r {
        eprintln!("tempus: notify-send failed: {e}");
    }
}

// ---------------------------------------------------------------- alert sound

/// How the alert chime plays: on/off, loudness 0..1 (paplay volume, 1 = 100 %) and the
/// output (empty = the first analog sound card, so it reaches the speakers even when the
/// default output is a virtual cable).
#[derive(Clone, Debug, PartialEq)]
pub struct Chime {
    pub on: bool,
    pub volume: f32,
    pub sink: String,
}

/// A soft two-note chime, 16-bit mono WAV: up (330 → 440 Hz) for a price that rose to its
/// alert, down (440 → 330 Hz) for one that fell. Sine notes with smooth edges, no clicks.
pub fn chime_wav(up: bool) -> Vec<u8> {
    const RATE: u32 = 48_000;
    let notes: [f32; 2] = if up { [330.0, 440.0] } else { [440.0, 330.0] };
    let note = (RATE as f32 * 0.22) as usize;
    let gap = (RATE as f32 * 0.07) as usize;
    let mut pcm: Vec<i16> = Vec::with_capacity(2 * note + 2 * gap);
    for (i, f) in notes.iter().enumerate() {
        if i > 0 {
            pcm.extend(std::iter::repeat_n(0, gap));
        }
        for n in 0..note {
            let t = n as f32 / RATE as f32;
            // 15 ms rise, long soft fall
            let attack = (n as f32 / (RATE as f32 * 0.015)).min(1.0);
            let release = 1.0 - n as f32 / note as f32;
            let env = attack * release * release;
            let v = (std::f32::consts::TAU * f * t).sin() * env * 0.35;
            pcm.push((v * f32::from(i16::MAX)) as i16);
        }
    }
    pcm.extend(std::iter::repeat_n(0, gap));
    let data = (pcm.len() * 2) as u32;
    let mut w = Vec::with_capacity(44 + data as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes()); // PCM
    w.extend_from_slice(&1u16.to_le_bytes()); // mono
    w.extend_from_slice(&RATE.to_le_bytes());
    w.extend_from_slice(&(RATE * 2).to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data.to_le_bytes());
    for x in pcm {
        w.extend_from_slice(&x.to_le_bytes());
    }
    w
}

/// The first analog output in `pactl list short sinks` (id, name, driver, format, state).
pub fn pick_analog(list: &str) -> Option<String> {
    list.lines()
        .filter_map(|l| l.split('\t').nth(1))
        .find(|n| n.starts_with("alsa_output.") && n.contains("analog"))
        .map(str::to_owned)
}

/// The paplay arguments for a chime file.
pub fn paplay_args(file: &str, volume: f32, sink: Option<&str>) -> Vec<String> {
    let vol = (volume.clamp(0.0, 1.0) * 65536.0).round() as u32;
    let mut a = vec![format!("--volume={vol}")];
    if let Some(s) = sink.filter(|s| !s.is_empty()) {
        a.push(format!("--device={s}"));
    }
    a.push(file.to_owned());
    a
}

/// Play the chime on a thread (writes the WAV to the runtime folder once).
pub fn play_chime(up: bool, chime: &Chime) {
    if !chime.on || chime.volume <= 0.0 {
        return;
    }
    let c = chime.clone();
    std::thread::spawn(move || {
        // the private runtime folder, else our own data folder: never a shared /tmp, where a
        // planted symlink would make the write go somewhere else
        let dir = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(crate::store::data_dir, std::path::PathBuf::from);
        let file = dir.join(if up { "tempus-alert-up.wav" } else { "tempus-alert-down.wav" });
        // rewritten when it is not the chime of this build (a cut-off write, an old version)
        let wav = chime_wav(up);
        let current = std::fs::metadata(&file).is_ok_and(|m| m.len() == wav.len() as u64);
        // replaced in one step: written in place, a chime already playing from it (the
        // Settings test, the other alert) read a cut-off or empty file
        if !current && let Err(e) = crate::secure::write_private(&file, &wav) {
            // the only audible sign of an alert: its failure is at least in the log
            eprintln!("tempus: cannot write the alert chime {}: {e}", file.display());
            return;
        }
        let sink = if c.sink.trim().is_empty() {
            let mut cmd = std::process::Command::new("pactl");
            cmd.env_remove("TEMPUS_KEY_HEX").args(["list", "short", "sinks"]).stdout(std::process::Stdio::piped());
            run_for(&mut cmd, 5).and_then(|out| pick_analog(&String::from_utf8_lossy(&out)))
        } else {
            Some(c.sink.trim().to_owned())
        };
        let args = paplay_args(&file.to_string_lossy(), c.volume, sink.as_deref());
        let mut cmd = std::process::Command::new("paplay");
        cmd.env_remove("TEMPUS_KEY_HEX").args(&args);
        if run_for(&mut cmd, 15).is_none() {
            eprintln!("tempus: paplay failed or hung");
        }
    });
}

/// Run a sound tool for at most `secs` (stdout if piped); a hung one is killed, so a
/// stuck sound server does not hold a thread per chime.
fn run_for(cmd: &mut std::process::Command, secs: u64) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut child = cmd.stdin(std::process::Stdio::null()).spawn().ok()?;
    let until = std::time::Instant::now() + Duration::from_secs(secs);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if std::time::Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let mut out = Vec::new();
    if let Some(mut o) = child.stdout.take() {
        let _ = o.read_to_end(&mut out);
    }
    status.filter(|s| s.success()).map(|_| out)
}

// ---------------------------------------------------------------- chart

/// A trade on a chart: a dot, and its text when the pointer is on it.
struct Mark {
    x: f64,
    y: f64,
    color: Color32,
    label: String,
}

/// "Buy 0.01 BTC at € 52,000 (€ 520.00 + € 1.30 fee) · note" (a sell: "− € 1.30 fee")
fn trade_label(t: &Trade) -> String {
    let when = if t.time.is_empty() {
        t.date.format("%-d %b %Y").to_string()
    } else {
        format!("{} {}", t.date.format("%-d %b %Y"), t.time)
    };
    let side = if t.side == Side::Buy { "Buy" } else { "Sell" };
    // a sell's fee comes off what it brings
    let sign = if t.side == Side::Buy { '+' } else { '−' };
    let mut s = format!("{when}: {side} {} BTC at {} ({} {sign} {} fee)", btc(t.amount), money0(t.price), money(t.total()), money(t.fee));
    if !t.note.is_empty() {
        s.push_str(&format!(" · {}", t.note));
    }
    s
}

fn side_color(side: Side) -> Color32 {
    if side == Side::Buy { UP } else { SELL }
}

struct Series<'a> {
    name: &'a str,
    pts: &'a [(f64, f64)],
    color: Color32,
}

/// A line chart drawn with the painter: values on the right, first and last time at the
/// bottom, a cross-hair with the values under the pointer. `marks` are dots (trades).
fn chart(
    ui: &mut egui::Ui,
    height: f32,
    series: &[Series],
    marks: &[Mark],
    fmt_x: &dyn Fn(f64) -> String,
    fmt_y: &dyn Fn(f64) -> String,
) {
    let width = ui.available_width().max(120.0);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, height), Sense::hover());
    let p = ui.painter_at(rect);
    let small = FontId::proportional(11.0);
    let all = series.iter().flat_map(|s| s.pts.iter());
    let (mut x0, mut x1, mut y0, mut y1) = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
    for &(x, y) in all {
        x0 = x0.min(x);
        x1 = x1.max(x);
        y0 = y0.min(y);
        y1 = y1.max(y);
    }
    if x0 > x1 {
        p.text(rect.center(), Align2::CENTER_CENTER, "No data yet", small, theme::MUTED);
        return;
    }
    if x1 - x0 < 1e-9 {
        // one point (the first day): a range around it, so it still shows
        x0 -= 43_200_000.0; // 12 h in ms
        x1 += 43_200_000.0;
    }
    if y1 - y0 < 1e-9 {
        y0 -= 1.0;
        y1 += 1.0;
    }
    let pad = (y1 - y0) * 0.06;
    let (y0, y1) = (y0 - pad, y1 + pad);
    let plot = egui::Rect::from_min_max(rect.min, egui::pos2(rect.max.x - 78.0, rect.max.y - 16.0));
    let to = |x: f64, y: f64| {
        egui::pos2(
            plot.min.x + ((x - x0) / (x1 - x0)) as f32 * plot.width(),
            plot.max.y - ((y - y0) / (y1 - y0)) as f32 * plot.height(),
        )
    };
    // three value lines with their labels
    for i in 0..3 {
        let v = y0 + pad + (y1 - y0 - 2.0 * pad) * f64::from(i) / 2.0;
        let y = to(x0, v).y;
        p.line_segment(
            [egui::pos2(plot.min.x, y), egui::pos2(plot.max.x, y)],
            Stroke::new(1.0, theme::FAINT.gamma_multiply(0.5)),
        );
        p.text(egui::pos2(plot.max.x + 6.0, y), Align2::LEFT_CENTER, fmt_y(v), small.clone(), theme::MUTED);
    }
    p.text(egui::pos2(plot.min.x, rect.max.y), Align2::LEFT_BOTTOM, fmt_x(x0), small.clone(), theme::MUTED);
    p.text(egui::pos2(plot.max.x, rect.max.y), Align2::RIGHT_BOTTOM, fmt_x(x1), small.clone(), theme::MUTED);
    for s in series {
        let line: Vec<egui::Pos2> = s.pts.iter().map(|&(x, y)| to(x, y)).collect();
        if line.len() >= 2 {
            p.add(egui::Shape::line(line, Stroke::new(1.6, s.color)));
        }
    }
    let mut dots: Vec<(egui::Pos2, &Mark)> = Vec::new();
    for m in marks {
        // a trade without a time is put at noon: today's may lie ahead of the last candle
        let x = if m.x > x1 && m.x - x1 < 86_400_000.0 { x1 } else { m.x };
        if x >= x0 && x <= x1 {
            let at = to(x, m.y.clamp(y0, y1));
            p.circle_filled(at, 4.5, m.color);
            p.circle_stroke(at, 4.5, Stroke::new(1.0, theme::BG));
            dots.push((at, m));
        }
    }
    let Some(hover) = resp.hover_pos().filter(|h| plot.contains(*h)) else {
        return;
    };
    // the pointer on a trade: its details (all trades on that spot)
    let near: Vec<&(egui::Pos2, &Mark)> = dots.iter().filter(|(at, _)| at.distance(hover) <= 9.0).collect();
    if !near.is_empty() {
        for (at, m) in &near {
            p.circle_stroke(*at, 7.0, Stroke::new(1.5, m.color));
        }
        // at most 8 lines: an import puts 30 fills of a day on one dot, and the tip, as
        // tall as that, was cut off by the 200 px chart
        const TIP_LINES: usize = 8;
        let mut text = near.iter().take(TIP_LINES).map(|(_, m)| m.label.as_str()).collect::<Vec<_>>().join("\n");
        if near.len() > TIP_LINES {
            text.push_str(&format!("\n… and {} more on this day", near.len() - TIP_LINES));
        }
        let galley = p.layout_no_wrap(text, small, theme::TEXT);
        let size = galley.size() + egui::vec2(12.0, 8.0);
        let mut at = hover + egui::vec2(12.0, -12.0 - size.y);
        if at.x + size.x > rect.max.x {
            at.x = hover.x - 12.0 - size.x;
        }
        if at.y < rect.min.y {
            at.y = hover.y + 12.0;
        }
        p.rect_filled(egui::Rect::from_min_size(at, size), 6.0, theme::CARD_SOLID);
        p.galley(at + egui::vec2(6.0, 4.0), galley, theme::TEXT);
        return;
    }
    // cross-hair
    let hx = x0 + f64::from((hover.x - plot.min.x) / plot.width()) * (x1 - x0);
    let mut lines = vec![fmt_x(hx)];
    let mut snapped = None;
    for s in series {
        if s.pts.is_empty() {
            continue;
        }
        let i = s.pts.partition_point(|&(x, _)| x < hx).min(s.pts.len() - 1);
        let i = if i > 0 && (hx - s.pts[i - 1].0) < (s.pts[i].0 - hx) { i - 1 } else { i };
        let (x, y) = s.pts[i];
        snapped.get_or_insert(x);
        p.circle_filled(to(x, y), 3.5, s.color);
        lines.push(format!("{}: {}", s.name, fmt_y(y)));
    }
    if let Some(x) = snapped {
        lines[0] = fmt_x(x);
        let sx = to(x, y0).x;
        p.line_segment(
            [egui::pos2(sx, plot.min.y), egui::pos2(sx, plot.max.y)],
            Stroke::new(1.0, theme::MUTED.gamma_multiply(0.6)),
        );
    }
    let text = lines.join("\n");
    let galley = p.layout_no_wrap(text, small, theme::TEXT);
    let size = galley.size() + egui::vec2(12.0, 8.0);
    let mut at = hover + egui::vec2(12.0, 12.0);
    if at.x + size.x > rect.max.x {
        at.x = hover.x - 12.0 - size.x;
    }
    if at.y + size.y > rect.max.y {
        at.y = hover.y - 12.0 - size.y;
    }
    let bg = egui::Rect::from_min_size(at, size);
    p.rect_filled(bg, 6.0, theme::CARD_SOLID);
    p.galley(at + egui::vec2(6.0, 4.0), galley, theme::TEXT);
}

// ---------------------------------------------------------------- the screen part

#[derive(Default)]
struct Form {
    side: Side,
    date: String,
    time: String,
    price: String,
    /// The amount is typed as a total in the log's currency (else as BTC).
    by_total: bool,
    amount: String,
    fee: String,
    note: String,
    /// The date `fresh` filled in itself; while the field still holds it, it follows
    /// the calendar (Tempus stays open past midnight).
    auto_date: Option<String>,
}

impl Form {
    fn fresh() -> Self {
        let today = Local::now().date_naive().format("%Y-%m-%d").to_string();
        Self { date: today.clone(), auto_date: Some(today), ..Default::default() }
    }

    /// Moves an untouched, filled-in date on to today.
    fn follow_today(&mut self) {
        let today = Local::now().date_naive().format("%Y-%m-%d").to_string();
        if let Some(auto) = &self.auto_date {
            if *auto != self.date {
                self.auto_date = None; // the user typed a date: keep it
            } else if *auto != today {
                self.date = today.clone();
                self.auto_date = Some(today);
            }
        }
    }

    /// Anything typed (the date fills itself in).
    fn has_input(&self) -> bool {
        [&self.price, &self.amount, &self.fee, &self.note, &self.time].iter().any(|f| !f.trim().is_empty())
    }

    fn of(t: &Trade) -> Self {
        Self {
            side: t.side,
            date: t.date.format("%Y-%m-%d").to_string(),
            time: t.time.clone(),
            price: price_field(t.price),
            by_total: false,
            amount: format!("{}", t.amount),
            fee: format!("{}", t.fee),
            note: t.note.clone(),
            auto_date: None,
        }
    }

    /// (BTC, price) from the fields, when both are there.
    fn amounts(&self) -> Option<(f64, f64)> {
        let price = parse_price(&self.price).filter(|p| *p > 0.0)?;
        // a total is read like a price: "1.500" is 1,500 (as the price field reads it),
        // a BTC amount "1.500" stays 1.5
        let a = if self.by_total { parse_price(&self.amount) } else { parse_btc(&self.amount) }
            .filter(|a| *a > 0.0)?;
        // to the satoshi, as exchanges show it: a later sell typed with 8 decimals then
        // matches; never non-finite (saved as null, the whole log would fail to load)
        let btc = ((if self.by_total { a / price } else { a }) * 1e8).round() / 1e8;
        // an amount under half a satoshi (a tiny total's worth) rounds to 0 BTC: no trade
        (btc.is_finite() && btc > 0.0).then_some((btc, price))
    }

    fn trade(&self, id: u64) -> Result<Trade, String> {
        let date = store::parse_date(&self.date).ok_or("Date as YYYY-MM-DD, please")?;
        let time = parse_time(&self.time).ok_or("Time as HH:MM, or leave it empty")?;
        if parse_price(&self.price).filter(|p| *p > 0.0).is_none() {
            return Err("The price per BTC is missing".into());
        }
        let (amount, price) = self.amounts().ok_or("The amount is missing")?;
        // a typo such as 1e305 BTC would make the worth inf and the result NaN, saved
        // and drawn from then on
        if amount > MAX_BTC {
            return Err("More than 21 million BTC: check the amount".into());
        }
        if price > MAX_PRICE {
            return Err("That price per BTC is not believable: check it".into());
        }
        // (a typo year such as 0226 would also send a negative start to the price feed)
        if date < NaiveDate::from_ymd_opt(2009, 1, 3).unwrap_or(NaiveDate::MIN) {
            return Err("Bitcoin did not exist before 2009: check the date".into());
        }
        if date > chrono::Local::now().date_naive() + chrono::Days::new(1) {
            return Err("That date is in the future".into());
        }
        let fee = if self.fee.trim().is_empty() {
            0.0
        } else {
            // a fee is small: "1,125" is 1.125 (Belgian decimal comma), not 1125 as a price would be
            parse_btc(&self.fee).ok_or("The fee is not a number")?
        };
        // amount and price are capped above; a fee typo such as 1e308 made the cost NaN
        if !fee.is_finite() || fee > amount * price {
            return Err("The fee is more than the trade is worth: check it".into());
        }
        Ok(Trade {
            id,
            date,
            time,
            side: self.side,
            amount,
            price,
            fee,
            note: self.note.trim().to_owned(),
            ext_id: String::new(),
        })
    }
}

/// File name, the plan (or why there is none), and the trades it was checked against (by id).
type PlanReply = (String, Result<crate::import::Plan, String>, std::collections::HashMap<u64, Trade>);

pub struct TradesUi {
    book: Book,
    dirty: bool,
    ticker: Feed<Ticker>,
    /// Last 24 hours for the card.
    spark: Feed<Vec<Candle>>,
    /// The page's price chart.
    chart: Feed<Vec<Candle>>,
    /// Daily closes since the first trade, for the follow-up.
    days: Feed<Vec<Candle>>,
    range: Range,
    form: Form,
    /// A new trade half typed when Edit was clicked on a row: back after Save or Cancel.
    draft: Option<Form>,
    /// portfolio.json lost something at load and no copy of it could be made yet.
    copy_owed: bool,
    editing: Option<u64>,
    confirm_delete: Option<u64>,
    msg: Option<(String, bool)>,
    /// An exchange export read and waiting for "Import" (file name, what it adds).
    /// The plan, with the ids of the trades it was checked against: the plan already
    /// decided about those, the confirm step only checks trades added since.
    import: Option<(String, crate::import::Plan, std::collections::HashMap<u64, Trade>)>,
    /// When the preview shown now came in: its Import button waits a moment, so a click
    /// aimed at the preview before it (a second file read meanwhile) is not taken for a
    /// click on this one, which nobody had seen yet.
    import_shown_at: Option<std::time::Instant>,
    /// The file dialog runs on a thread: its answer.
    picking: Option<std::sync::mpsc::Receiver<Result<Option<std::path::PathBuf>, String>>>,
    /// An export being read on a thread: (file name, what it adds).
    planning: Option<std::sync::mpsc::Receiver<PlanReply>>,
    /// Why the last export could not be read.
    import_err: Option<String>,
    /// Text typed for a new price alert.
    alert_text: String,
    alert_err: Option<String>,
    /// The ticker fetch the alerts were last checked against.
    alerts_seen: Option<crate::boot::Boot>,
    /// Bumped at every change of the trades: the cached views below are made again.
    rev: u64,
    /// The trades sorted, with their summary, as of `rev`.
    log_view: Option<(u64, LogView)>,
    /// The follow-up history, as of `rev` and the daily prices' arrival number
    /// (`FeedState::arrived`).
    hist_view: Option<(u64, u64, std::sync::Arc<Vec<Point>>)>,
    /// Rows of the trade log shown (newest first); "Show more" adds `LOG_PAGE`.
    log_shown: usize,
}

const LOG_PAGE: usize = 200;

/// The trades sorted by time, with their summary.
type LogView = std::sync::Arc<(Vec<Trade>, Summary)>;

fn portfolio_file() -> std::path::PathBuf {
    store::data_dir().join("portfolio.json")
}

impl TradesUi {
    pub fn load() -> Self {
        let path = portfolio_file();
        store::take_dropped();
        let mut book: Book = store::load_json(&path);
        // a trade or alert was left out, or a newer build wrote the file (its new fields
        // go on the next save): keep the file as it was before it is saved without them.
        // A copy that cannot be made now is owed: no save until it is made (as for
        // planner.json), else the left-out trades were gone with the next edit.
        let dropped = store::take_dropped();
        let copy_owed = (dropped || book.version > 1) && path.exists() && !store::try_keep_copy(&path);
        book.version = 1;
        Self {
            book,
            dirty: false,
            ticker: Feed::default(),
            spark: Feed::default(),
            chart: Feed::default(),
            days: Feed::default(),
            range: Range::default(),
            form: Form::fresh(),
            draft: None,
            copy_owed,
            editing: None,
            confirm_delete: None,
            msg: None,
            import: None,
            import_shown_at: None,
            picking: None,
            planning: None,
            import_err: None,
            alert_text: String::new(),
            alert_err: None,
            alerts_seen: None,
            rev: 0,
            log_view: None,
            hist_view: None,
            log_shown: LOG_PAGE,
        }
    }

    /// The trades changed (added, edited, deleted, imported).
    fn touched(&mut self) {
        self.rev += 1;
        self.dirty = true;
    }

    /// The trades sorted by time, and their summary (cached until they change).
    fn log_view(&mut self) -> LogView {
        if let Some((rev, v)) = &self.log_view
            && *rev == self.rev
        {
            return v.clone();
        }
        let sorted: Vec<Trade> = self.book.sorted().into_iter().cloned().collect();
        let sum = Summary::of(&sorted);
        let v = std::sync::Arc::new((sorted, sum));
        self.log_view = Some((self.rev, v.clone()));
        v
    }

    pub fn dirty(&self) -> bool {
        self.dirty
    }

    /// False when saving failed (it stays dirty and is tried again).
    pub fn save_if_dirty(&mut self) -> bool {
        if !self.dirty {
            return true;
        }
        if self.copy_owed {
            if !store::try_keep_copy(&portfolio_file()) {
                eprintln!("tempus: no copy of portfolio.json could be kept; not saving over it yet");
                return false;
            }
            self.copy_owed = false;
        }
        match store::save_json(&portfolio_file(), &self.book) {
            Ok(()) => {
                self.dirty = false;
                true
            }
            Err(e) => {
                eprintln!("tempus: saving the portfolio failed: {e}");
                false
            }
        }
    }

    /// Ask the price source for what is on screen when it is due. Call every frame.
    pub fn refresh(&mut self, ctx: &egui::Context, card: bool, page: bool) {
        set_currency(self.book.currency);
        if !card && !page {
            return;
        }
        let (src, q, base) = (self.book.price_source(), self.book.currency, self.book.feed_key());
        if self.ticker.due_capped(&base, PRICE_EVERY, PRICE_RETRY_MAX) {
            self.ticker.fetch(ctx, base.clone(), move || src.ticker(q));
        }
        let key = format!("{base}-spark");
        if card && self.spark.due(&key, Duration::from_secs(5 * 60)) {
            self.spark.fetch(ctx, key, move || src.recent(q, Iv::M15, 96, now_ms()));
        }
        if page {
            let first = self.book.first_ms();
            // since the first trade: the chart draws the `days` feed below (the same
            // daily series; a second fetch of it doubled the requests of a small-page source)
            if let Some((iv, n)) = self.range.query() {
                let key = format!("{base}-{iv:?}-{n}");
                if self.chart.due(&key, self.range.every()) {
                    self.chart.fetch(ctx, key, move || src.recent(q, iv, n, now_ms()));
                }
            }
            if let Some(first) = first {
                let key = format!("{base}-days-{first}");
                if self.days.due(&key, Duration::from_secs(30 * 60)) {
                    let old = self.days.data_for(&key);
                    self.days
                        .fetch(ctx, key, move || src.daily_since(q, first, now_ms(), old));
                }
            }
        }
        ctx.request_repaint_after(PRICE_EVERY);
    }

    /// Runs every frame, also while the window is minimised: keeps the price coming while
    /// an alert waits, and fires the alerts it reaches. `on` = the Trades card is in use.
    /// `open`: the Trades card is open; a locked card's price levels stay out of the
    /// notification.
    pub fn tick(&mut self, ctx: &egui::Context, on: bool, open: bool, chime: &Chime) {
        if !on || !self.book.alerts.iter().any(Alert::armed) {
            return;
        }
        let every = Duration::from_secs(30);
        let (src, q, base) = (self.book.price_source(), self.book.currency, self.book.feed_key());
        if self.ticker.due_capped(&base, every, PRICE_RETRY_MAX) {
            self.ticker.fetch(ctx, base, move || src.ticker(q));
        }
        ctx.request_repaint_after(every);
        let (fetched, price) = self.ticker.with(|s| (s.fetched, s.data.as_ref().map(|t| t.last)));
        if fetched == self.alerts_seen {
            return;
        }
        self.alerts_seen = fetched;
        let Some(price) = price else { return };
        let mut fired = Vec::new();
        for a in self.book.alerts.iter_mut().filter(|a| a.hit(price)) {
            a.fired_at = Some(Local::now());
            a.fired_price = Some(price);
            fired.push(a.clone());
        }
        if fired.is_empty() {
            return;
        }
        self.dirty = true;
        self.save_if_dirty();
        // one chime, even when several alerts fire at once
        if let Some(a) = fired.first() {
            play_chime(a.above, chime);
        }
        for a in fired {
            notify(&a, price, open, &self.source_label());
        }
        ctx.request_repaint();
    }

    /// The alerts on the card: fired ones first, then the waiting ones, and a field for a new one.
    fn alerts_ui(&mut self, ui: &mut egui::Ui) {
        let price = self.price();
        let fresh = self.fresh_price();
        ui.add_space(4.0);
        let mut remove = None;
        let mut rearm = None;
        let mut list: Vec<&Alert> = self.book.alerts.iter().collect();
        list.sort_by(|a, b| a.armed().cmp(&b.armed()).then(a.target.total_cmp(&b.target)));
        for a in list {
            ui.horizontal_wrapped(|ui| {
                // fired is decided by the time alone (an older file or a hand edit may lack
                // the price)
                if let Some(at) = a.fired_at {
                    let p = a.fired_price.unwrap_or(a.target);
                    ui.label(
                        RichText::new(format!("🔔 {} reached: {} at {}", a.describe(), money0(p), at.format("%-d %b %H:%M")))
                            .color(theme::FOLLOW)
                            .strong(),
                    );
                    if ui.small_button("Again").on_hover_text("Wait for this price again, from the price now").clicked() {
                        rearm = Some(a.id);
                    }
                } else {
                    ui.label(RichText::new(format!("🔔 {}", a.describe())).color(if a.above { UP } else { DOWN }));
                    if let Some(p) = price {
                        ui.label(
                            RichText::new(format!("{} away", pct_signed((a.target - p) / p * 100.0)))
                                .small()
                                .color(theme::MUTED),
                        );
                    }
                }
                if ui.small_button("✖").on_hover_text("Remove this alert").clicked() {
                    remove = Some(a.id);
                }
            });
        }
        ui.horizontal(|ui| {
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.alert_text)
                    .hint_text(format!("{} or ±%", currency().symbol()))
                    .desired_width(120.0),
            );
            if r.changed() {
                self.alert_err = None; // the old complaint was about the old text
            }
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (ui.small_button("+ Alert").on_hover_text("A notification when the price gets there, e.g. 60000, -5% or +10%").clicked() || enter)
                && !self.alert_text.trim().is_empty()
            {
                match (parse_alert(&self.alert_text, price), fresh) {
                    (Ok(target), Some(now)) => {
                        // never an id an existing alert has (next_alert may be missing)
                        let top = self.book.alerts.iter().map(|a| a.id).max().unwrap_or(0);
                        self.book.next_alert = self.book.next_alert.max(top.saturating_add(1)).max(1);
                        let id = self.book.next_alert;
                        self.book.next_alert = id.saturating_add(1);
                        self.book.alerts.push(Alert::new(id, target, now));
                        self.alert_text.clear();
                        self.alert_err = None;
                        self.dirty = true;
                    }
                    (Ok(_), None) if price.is_some() => {
                        self.alert_err = Some("The price shown is not recent: wait for a fresh one".into())
                    }
                    (Ok(_), None) => self.alert_err = Some("Waiting for the price first".into()),
                    (Err(e), _) => self.alert_err = Some(e),
                }
            }
        });
        if let Some(e) = &self.alert_err {
            ui.label(RichText::new(e).small().color(DOWN));
        }
        if let Some(id) = remove {
            self.book.alerts.retain(|a| a.id != id);
            self.dirty = true;
            // an old "not recent" / "at that alert now" line no longer belongs anywhere
            self.alert_err = None;
        }
        if rearm.is_some() && fresh.is_none() {
            self.alert_err = Some("The price shown is not recent: wait for a fresh one".into());
        }
        if let Some(id) = rearm
            && let Some(now) = fresh
            && let Some(a) = self.book.alerts.iter_mut().find(|a| a.id == id)
        {
            if (a.target - now).abs() < 0.5 {
                self.alert_err = Some("The price is at that alert now".into());
            } else {
                *a = Alert::new(a.id, a.target, now);
                self.dirty = true;
                self.alert_err = None;
            }
        }
    }

    fn price(&self) -> Option<f64> {
        self.ticker.with(|s| s.data.as_ref().map(|t| t.last))
    }

    /// The form after an edit ends: the new trade put aside at Edit, else a fresh one.
    fn restore_draft(&mut self) {
        self.form = self.draft.take().unwrap_or_else(Form::fresh);
        self.form.follow_today();
    }

    /// The price only when it is recent and the last fetch worked: an alert's direction
    /// (above / below) is set from it, and an old price would set it the wrong way.
    fn fresh_price(&self) -> Option<f64> {
        self.ticker.with(|s| {
            let recent = s.fetched.is_some_and(|f| f.elapsed() < Duration::from_secs(90));
            (recent && s.error.is_none()).then(|| s.data.as_ref().map(|t| t.last)).flatten()
        })
    }

    /// "BTC-EUR": the market of the log's currency.
    pub fn market(&self) -> String {
        self.book.currency.market()
    }

    /// The price source and the log's currency, for the Settings page. The currency is
    /// fixed while the log holds trades or alerts: their figures are in it.
    pub fn source_ui(&mut self, ui: &mut egui::Ui) {
        let mut src = self.book.price_source();
        let q = self.book.currency;
        egui::ComboBox::from_id_salt("price-source")
            .selected_text(src.name())
            .show_ui(ui, |ui| {
                for e in Exchange::ALL.into_iter().filter(|e| e.has(q)) {
                    ui.selectable_value(&mut src, e, e.name());
                }
            });
        if src != self.book.price_source() {
            self.book.source = src;
            self.dirty = true;
        }
        let empty = self.book.trades.is_empty() && self.book.alerts.is_empty();
        let mut cur = q;
        ui.add_enabled_ui(empty, |ui| {
            egui::ComboBox::from_id_salt("log-currency")
                .selected_text(cur.code())
                .show_ui(ui, |ui| {
                    for c in Quote::ALL {
                        ui.selectable_value(&mut cur, c, c.code());
                    }
                });
        })
        .response
        .on_hover_text(if empty {
            "The currency of your trades and of the price"
        } else {
            "Your trades and alerts are in this currency: it can be changed while the log is empty"
        })
        .on_disabled_hover_text("Your trades and alerts are in this currency: it can be changed while the log is empty");
        if cur != q && empty {
            self.book.currency = cur;
            // keep the picked source when it has the new market, else one that does
            self.book.source = self.book.source.fallback(cur);
            self.dirty = true;
            set_currency(cur);
        }
        if let Some(n) = src.history_limit() {
            ui.label(RichText::new(format!("keeps about {n} days of history")).small().color(theme::MUTED))
                .on_hover_text("The follow-up starts there when your first trade is older");
        }
    }

    /// "Kraken BTC-EUR": where the price comes from.
    pub fn source_label(&self) -> String {
        format!("{} {}", self.book.price_source().name(), self.book.currency.market())
    }

    /// Big price, the 24 h change and where it comes from.
    fn price_line(&self, ui: &mut egui::Ui, size: f32) {
        let (t, err, busy, age) = self.ticker.with(|s| {
            (s.data.clone(), s.error.clone(), s.busy, s.ok_at.map(|f| f.elapsed().as_secs()))
        });
        ui.horizontal_wrapped(|ui| {
            match &t {
                Some(t) => {
                    ui.label(RichText::new(money0(t.last)).size(size).strong());
                    if let Some(c) = t.change_pct() {
                        ui.label(RichText::new(format!("{} {}", pct_signed(c), t.change_label())).color(tone(c)));
                    }
                }
                None if busy => {
                    ui.spinner();
                }
                None => {
                    ui.label(RichText::new("No price yet").color(theme::MUTED));
                }
            }
        });
        let mut src = self.source_label();
        if let Some(a) = age {
            src.push_str(&format!(" · {a} s ago"));
        }
        if let Some(e) = err {
            ui.label(RichText::new(format!("{src} · {e}")).small().color(DOWN));
        } else {
            ui.label(RichText::new(src).small().color(theme::MUTED));
        }
    }

    /// The dashboard card. `private` = false in streamer mode: the price only.
    /// True when the portfolio page should open.
    pub fn card_ui(&mut self, ui: &mut egui::Ui, private: bool, fee_pct: f32) -> bool {
        let mut open = false;
        egui::ScrollArea::vertical()
            .id_salt("trades-card")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.price_line(ui, 26.0);
                let spark = self.spark.with(|s| s.data.clone()).unwrap_or_default();
                if spark.len() >= 2 {
                    let pts: Vec<(f64, f64)> = spark.iter().map(|c| (c.t as f64, c.close)).collect();
                    let up = pts.last().unwrap().1 >= pts[0].1;
                    let h = (ui.available_height() - if private { 110.0 } else { 40.0 }).clamp(50.0, 110.0);
                    chart(
                        ui,
                        h,
                        &[Series { name: "Price", pts: &pts, color: if up { UP } else { DOWN } }],
                        &[],
                        &|x| local(x).map_or(String::new(), |d| d.format("%H:%M").to_string()),
                        &|y| money0(y),
                    );
                }
                if !private {
                    self.alerts_ui(ui);
                    return;
                }
                ui.add_space(4.0);
                let s = self.log_view().1;
                // a log of only sells (buys made elsewhere) still has a result and a warning
                if s.buys + s.sells == 0 {
                    ui.label(RichText::new("No trades in the log yet.").color(theme::MUTED));
                } else if let Some(p) = self.price() {
                    let fee = f64::from(fee_pct);
                    let open_r = s.open_result(p, fee);
                    egui::Grid::new("trades-card-sum").num_columns(2).spacing([10.0, 2.0]).show(ui, |ui| {
                        ui.label(RichText::new("Holding").color(theme::MUTED));
                        ui.label(format!("{} BTC · {}", btc(s.qty), money(s.qty * p)));
                        ui.end_row();
                        if s.cost > 0.0 {
                            ui.label(RichText::new("Open").color(theme::MUTED));
                            ui.label(
                                RichText::new(format!("{} ({})", money_signed(open_r), pct_signed(open_r / s.cost * 100.0)))
                                    .color(tone(open_r)),
                            );
                            ui.end_row();
                        }
                        if s.sells > 0 {
                            ui.label(RichText::new("Realised").color(theme::MUTED));
                            ui.label(RichText::new(money_signed(s.realised)).color(tone(s.realised)));
                            ui.end_row();
                        }
                    });
                }
                self.alerts_ui(ui);
                ui.add_space(4.0);
                if ui.button("Open portfolio").clicked() {
                    open = true;
                }
            });
        open
    }

    /// The full page: price chart, summary, follow-up chart, the trade log and its form.
    pub fn page_ui(&mut self, ui: &mut egui::Ui, fee_pct: f32) {
        self.take_file(ui.ctx());
        let fee = f64::from(fee_pct);
        let price = self.price();
        let view = self.log_view();
        // the revision `view` was taken at: the form and import below may bump `rev` in
        // this frame, and the follow-up chart must not cache the old list under the new one
        let view_rev = self.rev;
        let (sorted, sum) = (&view.0, view.1);
        egui::ScrollArea::vertical()
            .id_salt("trades-page")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("📈 Bitcoin portfolio").size(24.0).strong());
                    ui.add_space(12.0);
                    let busy = self.picking.is_some() || self.planning.is_some();
                    if ui
                        .add_enabled(!busy, egui::Button::new("Import exchange export…"))
                        .on_hover_text(format!(
                            "The trade history CSV of your exchange (or drop it on this page): {}. \
                             The exchange is found from the file's columns. Only BTC buys and sells in {} \
                             are read; you see what it adds first.",
                            crate::import::known_exchanges(),
                            self.book.currency.code()
                        ))
                        .clicked()
                    {
                        self.pick_file(ui.ctx());
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        for r in Range::ALL.iter().rev() {
                            ui.selectable_value(&mut self.range, *r, r.label());
                        }
                    });
                });
                self.import_ui(ui);
                self.price_line(ui, 30.0);
                if let Some(t) = self.ticker.with(|s| s.data.clone()) {
                    let f = |v: Option<f64>| v.map_or("–".into(), money0);
                    ui.label(
                        RichText::new(format!(
                            "24 h low {} · high {} · bid {} · ask {} · volume {} BTC",
                            f(t.low),
                            f(t.high),
                            f(t.bid),
                            f(t.ask),
                            t.volume.map_or("–".into(), |v| grouped(v, 2)),
                        ))
                        .small()
                        .color(theme::MUTED),
                    );
                }
                ui.add_space(6.0);
                self.price_chart(ui, sorted);
                ui.add_space(12.0);
                ui.columns(2, |cols| {
                    self.summary_ui(&mut cols[0], &sum, price, fee);
                    // "Now" fills a trade's price: only a fresh one, never an old one shown
                    // as current
                    self.form_ui(&mut cols[1], self.fresh_price(), fee);
                });
                if sum.buys > 0 {
                    ui.add_space(12.0);
                    self.follow_up_ui(ui, sorted, view_rev, fee);
                }
                ui.add_space(12.0);
                self.list_ui(ui, sorted, price);
            });
    }

    /// Ask for the export file with a dialog (on a thread: zenity blocks).
    fn pick_file(&mut self, ctx: &egui::Context) {
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let out = crate::store::dialog(&[
                "--file-selection",
                "--title=Trade history export of your exchange (CSV)",
                "--file-filter=CSV files | *.csv *.CSV",
                "--file-filter=All files | *",
            ])
            .output();
            // a dialog that could not start is not the same as a cancelled one
            let path = match out {
                Err(e) => Err(format!("The file dialog (zenity) could not start: {e}. Drop the file on this page instead.")),
                // the bytes as they are: a lossy copy of a name that is not UTF-8 (U+FFFD in
                // it) was a file that does not exist
                Ok(o) => Ok(Some(o)
                    .filter(|o| o.status.success())
                    .map(|o| {
                        use std::os::unix::ffi::OsStrExt;
                        let raw = o.stdout.strip_suffix(b"\n").unwrap_or(&o.stdout).to_vec();
                        std::path::PathBuf::from(std::ffi::OsStr::from_bytes(&raw))
                    })
                    .filter(|p| !p.as_os_str().is_empty())),
            };
            let _ = tx.send(path);
            ctx.request_repaint();
        });
        self.picking = Some(rx);
    }

    /// A file from the dialog, or dropped on the page: read it into a preview.
    fn take_file(&mut self, ctx: &egui::Context) {
        let mut path = None;
        if let Some(rx) = &self.picking {
            match rx.try_recv() {
                Ok(p) => {
                    match p {
                        Ok(p) => path = p,
                        Err(e) => self.import_err = Some(e),
                    }
                    self.picking = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.picking = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        let dropped = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).find(|p| !p.as_os_str().is_empty()));
        if let Some(path) = path.or(dropped) {
            self.plan_file(ctx, path);
        }
        let Some(rx) = &self.planning else { return };
        let (name, read, known) = match rx.try_recv() {
            Ok(r) => r,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.planning = None;
                self.import = None;
                self.import_err = Some("Reading the file failed".into());
                return;
            }
        };
        self.planning = None;
        match read {
            Ok(plan) => {
                self.import = Some((name, plan, known));
                self.import_shown_at = Some(std::time::Instant::now());
                self.import_err = None;
            }
            Err(e) => {
                self.import = None;
                self.import_err = Some(format!("{name}: {e}"));
            }
        }
    }

    /// Read an export and work out what it adds, on a thread (a big file must not freeze
    /// the page); the answer is picked up by `take_file`.
    fn plan_file(&mut self, ctx: &egui::Context, path: std::path::PathBuf) {
        const MAX: u64 = 50 * 1024 * 1024;
        let name = path.file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned());
        // the size before reading: a huge file dropped by mistake is never read
        if let Ok(m) = std::fs::metadata(&path)
            && m.len() > MAX
        {
            self.import = None;
            self.import_err = Some(format!("{name}: the file is bigger than 50 MB"));
            return;
        }
        let existing = self.book.trades.clone();
        let currency = self.book.currency;
        let known: std::collections::HashMap<u64, Trade> = existing.iter().map(|t| (t.id, t.clone())).collect();
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            use std::io::Read as _;
            let read = std::fs::File::open(&path).map_err(|e| e.to_string()).and_then(|f| {
                let mut b = Vec::new();
                f.take(MAX + 1).read_to_end(&mut b).map_err(|e| e.to_string())?;
                if b.len() as u64 > MAX {
                    return Err("the file is bigger than 50 MB".into());
                }
                let text = String::from_utf8_lossy(&b).into_owned();
                crate::import::plan(&text, &existing, currency)
            });
            let _ = tx.send((name, read, known));
            ctx.request_repaint();
        });
        self.planning = Some(rx);
    }

    /// The preview of an export: what it adds, and the buttons.
    fn import_ui(&mut self, ui: &mut egui::Ui) {
        if let Some(e) = &self.import_err {
            let mut close = false;
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(e).color(DOWN));
                close = ui.small_button("OK").clicked();
            });
            if close {
                self.import_err = None;
            }
        }
        let settling = self.import_shown_at.is_some_and(|t| t.elapsed() < Duration::from_millis(600));
        if settling {
            ui.ctx().request_repaint_after(Duration::from_millis(650));
        }
        let Some((name, plan, _)) = &self.import else { return };
        let mut done = None;
        egui::Frame::new()
            .fill(theme::CARD_SOLID)
            .stroke(Stroke::new(1.0, theme::ACCENT.gamma_multiply(0.6)))
            .corner_radius(10)
            .inner_margin(12)
            .show(ui, |ui| {
                ui.label(RichText::new(format!("{}: {name}", plan.format)).strong());
                let buys = plan.new.iter().filter(|t| t.side == Side::Buy).count();
                let sells = plan.new.len() - buys;
                ui.label(format!(
                    "{} new BTC trade(s): {buys} buy(s), {sells} sell(s){}",
                    plan.new.len(),
                    match (plan.new.first(), plan.new.last()) {
                        (Some(a), Some(b)) => format!(", {} to {}", a.date.format("%-d %b %Y"), b.date.format("%-d %b %Y")),
                        _ => String::new(),
                    }
                ));
                // the totals: a number read 1000× off (a decimal comma taken for a
                // thousands separator) shows here before it is imported
                let tot = |side: Side| {
                    plan.new.iter().filter(|t| t.side == side).fold((0.0, 0.0, 0.0), |(b, e, f), t| {
                        (b + t.amount, e + t.total(), f + t.fee)
                    })
                };
                let mut sums = Vec::new();
                for (side, word) in [(Side::Buy, "bought"), (Side::Sell, "sold")] {
                    let (b, e, f) = tot(side);
                    if b > 0.0 {
                        sums.push(format!("{word} {} BTC for {} (fees {})", btc(b), money(e), money(f)));
                    }
                }
                if !sums.is_empty() {
                    ui.label(format!("In total: {}.", sums.join(", ")));
                }
                let mut skipped = Vec::new();
                if plan.known > 0 {
                    skipped.push(format!("{} already in the log", plan.known));
                }
                if plan.other > 0 {
                    skipped.push(format!("{} other row(s): deposits, withdrawals, other coins", plan.other));
                }
                if plan.other_currency > 0 {
                    skipped.push(format!(
                        "{} BTC trade(s) in another currency (the log is in {})",
                        plan.other_currency,
                        self.book.currency.code()
                    ));
                }
                if plan.not_done > 0 {
                    skipped.push(format!("{} not completed", plan.not_done));
                }
                if !skipped.is_empty() {
                    ui.label(RichText::new(format!("Left out: {}.", skipped.join(", "))).color(theme::MUTED));
                }
                if plan.fee_skipped > 0 {
                    ui.label(
                        RichText::new(format!(
                            "{} trade(s) paid their fee in another coin: that fee is not counted.",
                            plan.fee_skipped
                        ))
                        .color(theme::FOLLOW),
                    );
                }
                if plan.fee_btc > 0 {
                    ui.label(
                        RichText::new(format!(
                            "{} trade(s) paid their fee in BTC. The export does not always say whether that fee came \
                             off the amount: they are marked in the log; if the BTC held differs from the \
                             exchange's, correct their amount there.",
                            plan.fee_btc
                        ))
                        .color(theme::FOLLOW),
                    );
                }
                if plan.bad_count > 0 {
                    let lines: Vec<String> = plan.bad.iter().map(|(l, e)| format!("line {l}: {e}")).collect();
                    ui.label(
                        RichText::new(format!("{} row(s) could not be read ({})", plan.bad_count, lines.join("; ")))
                            .color(DOWN),
                    );
                }
                ui.horizontal(|ui| {
                    if !plan.new.is_empty()
                        && ui
                            .add_enabled(!settling, egui::Button::new(RichText::new(format!("Import {} trade(s)", plan.new.len())).strong()))
                            .clicked()
                    {
                        done = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        done = Some(false);
                    }
                });
            });
        ui.add_space(6.0);
        match done {
            Some(true) => {
                let (_, plan, known) = self.import.take().unwrap();
                let src = plan.format;
                // the plan was made against the log as it was when the file was read; a
                // trade added (or another export imported) since then is not added twice
                let mut n = 0;
                let mut skipped = 0;
                // only trades added since the plan: it already matched the old log, and
                // matching an edited old trade again would drop a real fill
                let fresh: Vec<Trade> =
                    self.book.trades.iter().filter(|o| !known.contains_key(&o.id)).cloned().collect();
                // each fresh trade stands for one row only, as in the plan
                let mut used = vec![false; fresh.len()];
                self.book.sync_next_id();
                for mut t in plan.new {
                    // both from an export: the transaction id decides (two equal fills
                    // in one second are two trades); else the plan's rule: the same day
                    // and side, amount and price within 0.5 % (a trade typed while the
                    // preview was open has the rounded or "Now" price).
                    let hit = fresh.iter().enumerate().position(|(k, o)| {
                        !used[k]
                            && if !t.ext_id.is_empty() && !o.ext_id.is_empty() {
                                o.ext_id == t.ext_id
                            } else {
                                crate::import::same(o, &t)
                            }
                    });
                    if let Some(k) = hit {
                        used[k] = true;
                        skipped += 1;
                        continue;
                    }
                    t.id = self.book.take_id();
                    self.book.trades.push(t);
                    n += 1;
                }
                if n > 0 {
                    self.touched();
                }
                let msg = if skipped > 0 {
                    format!("Imported {n} trade(s) from the {src} ({skipped} already in the log)")
                } else {
                    format!("Imported {n} trade(s) from the {src}")
                };
                self.msg = Some((msg, false));
            }
            Some(false) => self.import = None,
            None => {}
        }
    }

    fn price_chart(&self, ui: &mut egui::Ui, sorted: &[Trade]) {
        let feed = if self.range.query().is_some() { &self.chart } else { &self.days };
        let (candles, busy, err) = feed.with(|s| (s.data.clone(), s.busy, s.error.clone()));
        let Some(candles) = candles else {
            ui.horizontal(|ui| {
                if busy {
                    ui.spinner();
                }
                // "since my first trade" is not fetched before there is one
                let idle = if sorted.is_empty() && self.range.query().is_none() { "No trades yet" } else { "Loading the chart…" };
                ui.label(RichText::new(err.unwrap_or_else(|| idle.into())).color(theme::MUTED));
            });
            ui.add_space(200.0);
            return;
        };
        let pts: Vec<(f64, f64)> = candles.iter().map(|c| (c.t as f64, c.close)).collect();
        let marks: Vec<Mark> = sorted
            .iter()
            .filter_map(|t| {
                let time = trade_time(&t.time).unwrap_or(NaiveTime::from_hms_opt(12, 0, 0)?);
                let naive = t.date.and_time(time);
                let at = crate::eds::wall(&Local, naive)?;
                Some(Mark { x: at.timestamp_millis() as f64, y: t.price, color: side_color(t.side), label: trade_label(t) })
            })
            .collect();
        let first = pts.first().map_or(f64::MAX, |p| p.0);
        let shown = marks.iter().filter(|m| m.x >= first).count();
        let intraday = self.range.intraday();
        chart(
            ui,
            220.0,
            &[Series { name: "Close", pts: &pts, color: theme::ACCENT }],
            &marks,
            &|x| {
                if intraday {
                    local(x).map_or(String::new(), |d| d.format("%a %-d %b %H:%M").to_string())
                } else {
                    // daily candles sit on their UTC day (a local date is a day early west of UTC)
                    utc_day(x)
                }
            },
            &|y| money0(y),
        );
        if !marks.is_empty() {
            let outside = marks.len() - shown;
            let more = if outside > 0 {
                format!(" {outside} older trade(s) are outside this range: pick a longer one.")
            } else {
                String::new()
            };
            ui.label(
                RichText::new(format!(
                    "Dots: your buys (green) and sells (pink) at their price; point at one for the details.{more}"
                ))
                .small()
                .color(theme::MUTED),
            );
        }
    }

    fn summary_ui(&self, ui: &mut egui::Ui, s: &Summary, price: Option<f64>, fee: f64) {
        ui.label(RichText::new("Portfolio").size(18.0).strong());
        if s.buys + s.sells == 0 {
            ui.label(RichText::new("Add your buys and sells on the right to follow them here.").color(theme::MUTED));
            return;
        }
        let row = |ui: &mut egui::Ui, k: &str, v: RichText| {
            ui.label(RichText::new(k).color(theme::MUTED));
            ui.label(v);
            ui.end_row();
        };
        egui::Grid::new("trades-summary").num_columns(2).spacing([14.0, 4.0]).show(ui, |ui| {
            row(ui, "Holding", RichText::new(format!("{} BTC", btc(s.qty))).strong());
            if let Some(a) = s.avg() {
                row(ui, "Average buy price", RichText::new(money(a)));
            }
            row(ui, "Cost of what you hold", RichText::new(money(s.cost)));
            if let Some(p) = price {
                row(ui, "Worth now", RichText::new(money(s.qty * p)).strong());
                row(
                    ui,
                    &format!("After a {fee:.2} % sell fee"),
                    RichText::new(money(s.net_worth(p, fee))),
                );
                let o = s.open_result(p, fee);
                let pct = if s.cost > 0.0 { format!(" ({})", pct_signed(o / s.cost * 100.0)) } else { String::new() };
                row(ui, "Open result", RichText::new(format!("{}{pct}", money_signed(o))).color(tone(o)).strong());
                if let Some(a) = s.avg() {
                    // the price where selling everything breaks even, sell fee included
                    let even = a / (1.0 - fee / 100.0);
                    row(ui, "Break-even price", RichText::new(money0(even)));
                }
            }
            if s.sells > 0 {
                row(ui, "Realised by sells", RichText::new(money_signed(s.realised)).color(tone(s.realised)));
            }
            if let Some(p) = price {
                let t = s.total_result(p, fee);
                let pct = if s.spent > 0.0 { format!(" ({} of all spent)", pct_signed(t / s.spent * 100.0)) } else { String::new() };
                row(ui, "Total result", RichText::new(format!("{}{pct}", money_signed(t))).color(tone(t)).strong());
            }
            row(ui, "Spent on buys", RichText::new(money(s.spent)));
            if s.sells > 0 {
                row(ui, "Received from sells", RichText::new(money(s.received)));
            }
            row(ui, "Fees paid", RichText::new(money(s.fees)));
            let n = |k: usize, one: &str, many: &str| format!("{k} {}", if k == 1 { one } else { many });
            row(ui, "Trades", RichText::new(format!("{} · {}", n(s.buys, "buy", "buys"), n(s.sells, "sell", "sells"))));
        });
        if s.oversold {
            ui.label(
                RichText::new("A sell is bigger than what was held at that time: a buy is missing from the log.")
                    .color(DOWN),
            );
        }
        if price.is_none() {
            ui.label(RichText::new("Waiting for the price…").color(theme::MUTED));
        }
    }

    fn form_ui(&mut self, ui: &mut egui::Ui, price: Option<f64>, fee: f64) {
        let editing = self.editing;
        if editing.is_none() {
            self.form.follow_today();
        }
        ui.label(RichText::new(if editing.is_some() { "Change the trade" } else { "Add a trade" }).size(18.0).strong());
        let f = &mut self.form;
        let sym = currency().symbol();
        egui::Grid::new("trade-form").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
            ui.label("Side");
            ui.horizontal(|ui| {
                ui.selectable_value(&mut f.side, Side::Buy, RichText::new("Buy").color(UP));
                ui.selectable_value(&mut f.side, Side::Sell, RichText::new("Sell").color(SELL));
            });
            ui.end_row();
            ui.label("Date");
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut f.date).hint_text("YYYY-MM-DD").desired_width(100.0));
                if ui.small_button("Today").clicked() {
                    f.date = Local::now().date_naive().format("%Y-%m-%d").to_string();
                }
                ui.add(egui::TextEdit::singleline(&mut f.time).hint_text("HH:MM").desired_width(70.0));
            });
            ui.end_row();
            ui.label(format!("Price per BTC ({sym})"));
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut f.price).hint_text("55942.10").desired_width(120.0));
                if let Some(p) = price
                    && ui.small_button("Now").on_hover_text("Fill in the current price (not offered while the price is old or could not be fetched)").clicked()
                {
                    f.price = format!("{p}");
                }
            });
            ui.end_row();
            ui.label("Amount");
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut f.amount)
                        .hint_text(if f.by_total { format!("{sym} total") } else { "BTC".to_owned() })
                        .desired_width(120.0),
                );
                ui.selectable_value(&mut f.by_total, false, "BTC");
                ui.selectable_value(&mut f.by_total, true, format!("{sym} total"))
                    .on_hover_text("BTC × price, without the fee");
            });
            ui.end_row();
            ui.label(format!("Fee ({sym})"));
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut f.fee).hint_text("0.00").desired_width(80.0));
                if let Some((a, p)) = f.amounts()
                    && ui
                        .small_button(format!("{fee:.2} %"))
                        .on_hover_text("Fill in the fee at the percentage from Settings")
                        .clicked()
                {
                    f.fee = format!("{:.2}", a * p * fee / 100.0);
                }
            });
            ui.end_row();
            ui.label("Note");
            ui.add(egui::TextEdit::singleline(&mut f.note).hint_text("optional").desired_width(220.0));
            ui.end_row();
        });
        if let Some((a, p)) = f.amounts() {
            // read as Form::trade saves it: "1,125" is a euro and a bit, not 1125
            let fee_v = parse_btc(&f.fee).unwrap_or(0.0);
            let what = if f.side == Side::Buy { "pays" } else { "brings" };
            let net = if f.side == Side::Buy { a * p + fee_v } else { a * p - fee_v };
            ui.label(
                RichText::new(format!("{} BTC at {} = {} · {what} {} with the fee", btc(a), money(p), money(a * p), money(net)))
                    .color(theme::MUTED),
            );
        }
        ui.horizontal(|ui| {
            let label = if editing.is_some() { "Save changes" } else { "Add trade" };
            if ui.button(RichText::new(label).strong()).clicked() {
                let id = editing.unwrap_or_else(|| self.book.new_id());
                match self.form.trade(id) {
                    Ok(t) => {
                        if let Some(old) = self.book.trades.iter_mut().find(|x| x.id == id) {
                            // an imported trade keeps its exchange id (no double import)
                            let ext = std::mem::take(&mut old.ext_id);
                            *old = Trade { ext_id: ext, ..t };
                            self.msg = Some(("Trade changed".into(), false));
                        } else {
                            self.book.trades.push(t);
                            self.msg = Some(("Trade added".into(), false));
                        }
                        self.touched();
                        self.editing = None;
                        let keep_date = self.form.date.clone();
                        let keep_auto = self.form.auto_date.take().filter(|a| *a == keep_date);
                        self.form = Form::fresh();
                        // after adding, the next trade likely has the same date; after
                        // "Save changes" the date was the edited (maybe old) trade's:
                        // a fresh form that follows today then, or the new trade that
                        // was being typed before Edit
                        if editing.is_none() {
                            self.form.date = keep_date;
                            self.form.auto_date = keep_auto;
                        } else {
                            self.restore_draft();
                        }
                    }
                    Err(e) => self.msg = Some((e, true)),
                }
            }
            if editing.is_some() && ui.button("Cancel").clicked() {
                self.editing = None;
                self.restore_draft();
                self.msg = None;
            }
            if let Some((m, bad)) = &self.msg {
                ui.label(RichText::new(m).color(if *bad { DOWN } else { theme::MUTED }));
            }
        });
    }

    fn follow_up_ui(&mut self, ui: &mut egui::Ui, sorted: &[Trade], rev: u64, fee: f64) {
        ui.label(RichText::new("Follow-up").size(18.0).strong());
        // which daily prices are held (their arrival number, not a copy)
        let (days_id, busy, err) = self.days.with(|s| {
            let id = s.data.as_ref().map(|_| s.arrived);
            (id, s.busy, s.error.clone())
        });
        let Some(days_id) = days_id else {
            ui.horizontal(|ui| {
                if busy {
                    ui.spinner();
                }
                ui.label(RichText::new(err.unwrap_or_else(|| "Loading the daily prices…".into())).color(theme::MUTED));
            });
            return;
        };
        let hist = match &self.hist_view {
            Some((r, id, h)) if *r == rev && *id == days_id => h.clone(),
            _ => {
                let days = self.days.with(|s| s.data.clone()).unwrap_or_default();
                let refs: Vec<&Trade> = sorted.iter().collect();
                let h = std::sync::Arc::new(history(&refs, &days));
                self.hist_view = Some((rev, days_id, h.clone()));
                h
            }
        };
        if hist.is_empty() {
            ui.label(RichText::new("No daily prices since the first trade yet.").color(theme::MUTED));
            return;
        }
        let worth: Vec<(f64, f64)> = hist.iter().map(|p| (p.t as f64, p.worth)).collect();
        let cost: Vec<(f64, f64)> = hist.iter().map(|p| (p.t as f64, p.cost)).collect();
        let result: Vec<(f64, f64)> = hist.iter().map(|p| (p.t as f64, p.worth - p.cost + p.realised)).collect();
        // each trade on the worth line, on its day (the worth after that day's trades)
        let marks: Vec<Mark> = sorted
            .iter()
            .filter_map(|t| {
                let p = trade_point(&hist, t.date)?;
                Some(Mark { x: p.t as f64, y: p.worth, color: side_color(t.side), label: trade_label(t) })
            })
            .collect();
        ui.label(
            RichText::new(
                "Worth of your BTC at each day's close against what it cost; the result line adds the sells. \
                 Dots: your buys (green) and sells (pink); point at one for the details.",
            )
            .small()
            .color(theme::MUTED),
        );
        chart(
            ui,
            200.0,
            &[
                Series { name: "Worth", pts: &worth, color: theme::ACCENT },
                Series { name: "Cost", pts: &cost, color: theme::MUTED },
                Series { name: "Result", pts: &result, color: theme::FOLLOW },
            ],
            &marks,
            &|x| utc_day(x),
            &|y| money0(y),
        );
        // the change per period, from the daily closes
        let last = hist.last().unwrap();
        let back = |days_ago: i64| {
            let t = last.t - days_ago * 86_400_000;
            hist.iter().rev().find(|p| p.t <= t)
        };
        let res = |p: &Point| p.worth - p.cost + p.realised;
        ui.horizontal_wrapped(|ui| {
            for (name, d) in [("1 day", 1), ("7 days", 7), ("30 days", 30), ("1 year", 365)] {
                if let Some(p) = back(d) {
                    let ch = res(last) - res(p);
                    ui.label(RichText::new(format!("{name}:")).color(theme::MUTED));
                    ui.label(RichText::new(money_signed(ch)).color(tone(ch)));
                    ui.add_space(8.0);
                }
            }
        });
        let best = hist.iter().max_by(|a, b| res(a).total_cmp(&res(b)));
        let worst = hist.iter().min_by(|a, b| res(a).total_cmp(&res(b)));
        if let (Some(b), Some(w)) = (best, worst) {
            let day = |p: &Point| utc_day(p.t as f64);
            ui.label(
                RichText::new(format!(
                    "Best close: {} on {} · worst close: {} on {} (before a sell fee of {fee:.2} %)",
                    money_signed(res(b)),
                    day(b),
                    money_signed(res(w)),
                    day(w)
                ))
                .small()
                .color(theme::MUTED),
            );
        }
    }

    fn list_ui(&mut self, ui: &mut egui::Ui, sorted: &[Trade], price: Option<f64>) {
        ui.label(RichText::new("Trade log").size(18.0).strong());
        if sorted.is_empty() {
            ui.label(RichText::new("Nothing yet.").color(theme::MUTED));
            return;
        }
        let mut edit = None;
        let mut delete = None;
        egui::Grid::new("trade-log").num_columns(9).striped(true).spacing([14.0, 4.0]).show(ui, |ui| {
            for h in ["Date", "Side", "BTC", "Price", "Total", "Fee", "Against now", "Note", ""] {
                ui.label(RichText::new(h).color(theme::MUTED));
            }
            ui.end_row();
            // the newest rows only: a Grid lays out every row it is given, every frame
            for t in sorted.iter().rev().take(self.log_shown) {
                let when = if t.time.is_empty() { t.date.format("%-d %b %Y").to_string() } else { format!("{} {}", t.date.format("%-d %b %Y"), t.time) };
                ui.label(when);
                match t.side {
                    Side::Buy => ui.label(RichText::new("Buy").color(UP)),
                    Side::Sell => ui.label(RichText::new("Sell").color(SELL)),
                };
                ui.label(btc(t.amount));
                ui.label(money0(t.price));
                ui.label(money(t.total()));
                ui.label(money(t.fee));
                match price {
                    // a buy: what it would bring now minus what it cost; a sell: what it
                    // brought minus what it would bring now (positive = a good sell)
                    Some(p) => {
                        let r = match t.side {
                            Side::Buy => t.amount * p - t.total() - t.fee,
                            Side::Sell => t.total() - t.fee - t.amount * p,
                        };
                        ui.label(RichText::new(money_signed(r)).color(tone(r)))
                            .on_hover_text(if t.side == Side::Buy {
                                "Worth now minus what this buy cost"
                            } else {
                                "What this sell brought minus what the BTC is worth now"
                            });
                    }
                    None => {
                        ui.label("–");
                    }
                }
                ui.label(RichText::new(&t.note).color(theme::MUTED));
                ui.horizontal(|ui| {
                    if ui.small_button("Edit").clicked() {
                        edit = Some(t.clone());
                    }
                    if self.confirm_delete == Some(t.id) {
                        if ui.small_button(RichText::new("Really delete").color(DOWN)).clicked() {
                            delete = Some(t.id);
                        }
                        if ui.small_button("No").clicked() {
                            self.confirm_delete = None;
                        }
                    } else if ui.small_button("Delete").clicked() {
                        self.confirm_delete = Some(t.id);
                    }
                });
                ui.end_row();
            }
        });
        if sorted.len() > self.log_shown {
            let more = (sorted.len() - self.log_shown).min(LOG_PAGE);
            if ui.button(format!("Show {more} more ({} in all)", sorted.len())).clicked() {
                self.log_shown += LOG_PAGE;
            }
        }
        if let Some(t) = edit {
            // a new trade half typed is kept aside for after Save or Cancel; one being
            // edited is not new
            let typed = std::mem::replace(&mut self.form, Form::of(&t));
            if self.editing.is_none() && typed.has_input() {
                self.draft = Some(typed);
            }
            self.confirm_delete = None;
            self.editing = Some(t.id);
            self.msg = None;
        }
        if let Some(id) = delete {
            self.book.trades.retain(|t| t.id != id);
            self.confirm_delete = None;
            if self.editing == Some(id) {
                self.editing = None;
                self.restore_draft();
            }
            self.touched();
            self.msg = Some(("Trade deleted".into(), false));
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn one_unreadable_trade_does_not_empty_the_log() {
        let json = r#"{"version":1,"trades":[
            {"id":1,"date":"2026-11-01","time":"","side":"Buy","amount":0.1,"price":60000.0},
            {"id":2,"date":"2026-02-30","time":"","side":"Buy","amount":0.1,"price":60000.0}],
            "alerts":null}"#;
        let b: super::Book = serde_json::from_str(json).unwrap();
        assert_eq!(b.trades.len(), 1);
        assert!(b.alerts.is_empty());
        assert!(crate::store::take_dropped());
    }

    use super::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn a_price_too_big_for_f64_is_refused() {
        let huge = format!("1{}", ".000".repeat(110));
        assert_eq!(parse_price(&huge), None);
        assert_eq!(parse_price("60.000"), Some(60_000.0));
    }

    fn tr(id: u64, date: &str, side: Side, amount: f64, price: f64, fee: f64) -> Trade {
        Trade { id, date: d(date), time: String::new(), side, amount, price, fee, note: String::new(), ext_id: String::new() }
    }

    #[test]
    fn a_value_that_is_no_number_shows_a_dash() {
        for x in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                [money(x), money_signed(x), money0(x), pct_signed(x), btc(x)],
                ["–", "–", "–", "–", "–"],
                "{x}"
            );
        }
        assert_eq!(money(1.0), "€ 1.00");
    }

    #[test]
    fn separators_must_make_real_groups() {
        // real groups
        assert_eq!(parse_num("1,234,567"), Some(1234567.0));
        assert_eq!(parse_num("55,942.10"), Some(55942.1));
        assert_eq!(parse_num("55.942,10"), Some(55942.1));
        assert_eq!(parse_num("1.234.567,89"), Some(1234567.89));
        assert_eq!(parse_num("0,5"), Some(0.5));
        // separators that make no real groups: no number
        for bad in ["0,5,5", "1,2,3", "1,5.5", "1.5,5", "12,34,567", "1234,567,890"] {
            assert_eq!(parse_num(bad), None, "{bad}");
        }
        assert_eq!(parse_btc("0,5,5"), None);
        // words and marks around a number
        assert_eq!(parse_num("50 EUR"), Some(50.0));
        assert_eq!(parse_num("eur 1.234,5"), Some(1234.5));
        assert_eq!(parse_num("1\u{2019}234.5"), Some(1234.5));
        assert_eq!(parse_price("€ 60.000"), Some(60000.0));
    }

    #[test]
    fn a_time_without_seconds_spans_its_minute() {
        let t = |side: Side, time: &str, id: u64| Trade {
            id,
            date: NaiveDate::from_ymd_opt(2026, 11, 5).unwrap(),
            time: time.into(),
            side,
            amount: 0.01,
            price: 50_000.0,
            fee: 0.0,
            note: String::new(),
            ext_id: String::new(),
        };
        // a typed sell at 10:05 comes after an imported buy at 10:05:30
        assert!(t(Side::Buy, "10:05:30", 9).key() < t(Side::Sell, "10:05", 1).key());
        // a typed buy at 10:05 comes before a sell at 10:05:30
        assert!(t(Side::Buy, "10:05", 9).key() < t(Side::Sell, "10:05:30", 1).key());
        // seconds order as numbers, and the next minute still comes later
        assert!(t(Side::Buy, "10:05:09", 1).key() < t(Side::Buy, "10:05:10", 2).key());
        assert!(t(Side::Sell, "10:05", 1).key() < t(Side::Buy, "10:06", 2).key());
        assert_eq!(seconds_of("10:05:30.5"), Some(30_500));
        assert_eq!(seconds_of("10:05"), None);
    }

    #[test]
    fn what_reads_zero_is_not_coloured() {
        assert_eq!(tone(-0.0045), theme::MUTED);
        assert_eq!(tone(0.0049), theme::MUTED);
        assert_eq!(tone(0.0051), UP);
        assert_eq!(tone(-0.01), DOWN);
    }

    #[test]
    fn a_euro_total_below_a_satoshi_is_no_trade() {
        let f = Form { price: "60000".into(), amount: "0.0001".into(), by_total: true, ..Form::default() };
        assert!(f.amounts().is_none());
        let f = Form { price: "60000".into(), amount: "6".into(), by_total: true, ..Form::default() };
        assert_eq!(f.amounts(), Some((0.0001, 60000.0)));
    }

    #[test]
    fn the_edit_field_reads_the_price_back_the_same() {
        for p in [123.456, 60_000.0, 55_942.1, 1.5, 0.001, 1.234, 999.999, 54_321.987] {
            assert_eq!(parse_price(&price_field(p)), Some(p), "{p} -> {}", price_field(p));
        }
        assert_eq!(price_field(123.456), "123.4560");
        assert_eq!(price_field(55_942.1), "55942.1");
    }

    #[test]
    fn a_btc_amount_with_one_comma_is_a_decimal_comma() {
        assert_eq!(parse_btc("1,234"), Some(1.234));
        assert_eq!(parse_btc("0,5"), Some(0.5));
        assert_eq!(parse_btc("1,234.5"), Some(1234.5));
        assert_eq!(parse_btc("1,234,567"), Some(1_234_567.0));
        assert_eq!(parse_btc("0.0123"), Some(0.0123));
    }

    #[test]
    fn selling_all_after_a_euro_total_buy_leaves_nothing() {
        let f = Form { by_total: true, amount: "100".into(), price: "55942.1".into(), ..Form::default() };
        let (btc, price) = f.amounts().unwrap();
        assert_eq!(btc, 0.00178756); // to the satoshi, as the exchange shows it
        let mut s = Summary::default();
        s.add(&tr(1, "2026-01-01", Side::Buy, btc, price, 0.0));
        s.add(&tr(2, "2026-01-02", Side::Sell, 0.00178756, price, 0.0));
        assert_eq!(s.qty, 0.0);
        assert!(!s.oversold);
    }

    #[test]
    fn average_cost_with_fees() {
        let trades = [
            tr(1, "2026-01-01", Side::Buy, 0.01, 40000.0, 1.0), // cost 401
            tr(2, "2026-02-01", Side::Buy, 0.01, 60000.0, 1.5), // cost 601.5
            tr(3, "2026-03-01", Side::Sell, 0.01, 70000.0, 1.75), // brings 698.25
        ];
        let s = Summary::of(&trades);
        assert!((s.qty - 0.01).abs() < 1e-12);
        // the sell takes half the cost (501.25)
        assert!((s.cost - 501.25).abs() < 1e-9, "{}", s.cost);
        assert!((s.realised - (698.25 - 501.25)).abs() < 1e-9);
        assert!((s.avg().unwrap() - 50125.0).abs() < 1e-6);
        assert!((s.spent - 1002.5).abs() < 1e-9);
        assert!((s.fees - 4.25).abs() < 1e-9);
        // worth at 50,000 after a 0.25 % fee: 498.75 → open −2.5
        assert!((s.open_result(50000.0, 0.25) + 2.5).abs() < 1e-9);
        assert!(!s.oversold);
    }

    #[test]
    fn selling_everything_leaves_no_dust_and_oversell_is_flagged() {
        let trades = [
            tr(1, "2026-01-01", Side::Buy, 0.1, 30000.0, 0.0),
            tr(2, "2026-01-02", Side::Buy, 0.2, 30000.0, 0.0),
            tr(3, "2026-01-03", Side::Sell, 0.3, 31000.0, 0.0),
        ];
        let s = Summary::of(&trades);
        assert_eq!((s.qty, s.cost), (0.0, 0.0));
        assert!((s.realised - 300.0).abs() < 1e-6);
        assert!(s.avg().is_none());
        let s = Summary::of(&[tr(1, "2026-01-01", Side::Buy, 0.1, 100.0, 0.0), tr(2, "2026-01-02", Side::Sell, 0.2, 100.0, 0.0)]);
        assert!(s.oversold);
        assert_eq!(s.qty, 0.0);
    }

    #[test]
    fn book_sorts_by_date_then_time() {
        let mut a = tr(5, "2026-01-02", Side::Sell, 0.1, 1.0, 0.0);
        a.time = "09:00".into();
        let mut b = tr(6, "2026-01-02", Side::Buy, 0.1, 1.0, 0.0);
        b.time = "08:30".into();
        let c = tr(7, "2026-01-01", Side::Buy, 0.1, 1.0, 0.0);
        let book = Book { version: 1, trades: vec![a, b, c], ..Default::default() };
        let ids: Vec<u64> = book.sorted().iter().map(|t| t.id).collect();
        assert_eq!(ids, [7, 6, 5]);
    }

    #[test]
    fn seconds_order_trades_within_a_minute() {
        // a sell with the lower id but the later second; an old "HH:MM" trade too
        let mut s = tr(1, "2026-01-02", Side::Sell, 0.1, 1.0, 0.0);
        s.time = "10:00:40".into();
        let mut b = tr(2, "2026-01-02", Side::Buy, 0.1, 1.0, 0.0);
        b.time = "10:00:05".into();
        let mut old = tr(3, "2026-01-02", Side::Buy, 0.1, 1.0, 0.0);
        old.time = "10:00".into();
        let book = Book { version: 1, trades: vec![s, b, old], ..Default::default() };
        let ids: Vec<u64> = book.sorted().iter().map(|t| t.id).collect();
        assert_eq!(ids, [3, 2, 1]);
        // the form keeps seconds, and still takes HH:MM
        assert_eq!(parse_time("10:00:05").as_deref(), Some("10:00:05"));
        assert_eq!(parse_time("9.05").as_deref(), Some("09:05"));
        // the spellings store::time_key sorts
        assert_eq!(parse_time("10H30").as_deref(), Some("10:30"));
        for hour in ["9", "9u", "9h", "9:"] {
            assert_eq!(parse_time(hour).as_deref(), Some("09:00"), "{hour}");
        }
        assert_eq!(parse_time("930"), None);
        assert_eq!(parse_time("10U30").as_deref(), Some("10:30"));
        assert_eq!(parse_time("25:00"), None);
        // one digit of minutes or seconds is a typo, not 09:05
        assert_eq!(parse_time("9.5"), None);
        assert_eq!(parse_time("9:30:5"), None);
        // no leap second in a trade time (chrono reads "60")
        assert_eq!(parse_time("23:59:60"), None);
        assert_eq!(parse_time("23:59:59").as_deref(), Some("23:59:59"));
        assert_eq!(trade_time("10:00:05"), NaiveTime::from_hms_opt(10, 0, 5));
        assert_eq!(trade_time("10:00"), NaiveTime::from_hms_opt(10, 0, 0));
    }

    #[test]
    fn history_starts_at_the_first_trade() {
        let day = |s: &str| d(s).and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp_millis();
        let days: Vec<Candle> = ["2026-01-01", "2026-01-02", "2026-01-03", "2026-01-04"]
            .iter()
            .enumerate()
            .map(|(i, s)| Candle { t: day(s), high: 0.0, low: 0.0, close: 100.0 + i as f64 * 10.0 })
            .collect();
        let trades = [
            tr(1, "2026-01-02", Side::Buy, 1.0, 105.0, 0.0),
            tr(2, "2026-01-04", Side::Sell, 0.5, 130.0, 0.0),
        ];
        let refs: Vec<&Trade> = trades.iter().collect();
        let h = history(&refs, &days);
        assert_eq!(h.len(), 3);
        assert_eq!((h[0].worth, h[0].cost), (110.0, 105.0));
        assert_eq!(h[1].worth, 120.0);
        // after selling half at 130: 0.5 held, worth 65, realised 65 − 52.5
        assert_eq!((h[2].worth, h[2].cost, h[2].realised), (65.0, 52.5, 12.5));
    }

    #[test]
    fn a_trade_after_local_midnight_is_in_the_running_candle() {
        let day = |s: &str| d(s).and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp_millis();
        let days: Vec<Candle> =
            ["2026-11-29", "2026-11-30"].iter().map(|s| Candle { t: day(s), high: 0.0, low: 0.0, close: 100.0 }).collect();
        let trades = [tr(1, "2026-11-29", Side::Buy, 1.0, 90.0, 0.0), tr(2, "2026-12-01", Side::Buy, 1.0, 100.0, 0.0)];
        let refs: Vec<&Trade> = trades.iter().collect();
        // 00:30 in Brussels on 1 Dec: UTC is still 30 Nov
        let h = history_on(&refs, &days, d("2026-12-01"), d("2026-11-30"));
        assert_eq!((h[1].worth, h[1].cost), (200.0, 190.0));
        // only trade after local midnight: one point
        let h = history_on(&refs[1..], &days, d("2026-12-01"), d("2026-11-30"));
        assert_eq!(h.len(), 1);
        // an older candle list (no candle for today yet): left as it is
        let h = history_on(&refs, &days, d("2026-12-02"), d("2026-12-01"));
        assert_eq!(h[1].cost, 90.0);
    }

    #[test]
    fn trades_sit_on_their_day_of_the_follow_up() {
        let day = |s: &str| d(s).and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp_millis();
        let hist: Vec<Point> = ["2026-01-02", "2026-01-03", "2026-01-05"]
            .iter()
            .map(|s| Point { t: day(s), worth: 1.0, cost: 1.0, realised: 0.0 })
            .collect();
        assert_eq!(trade_point(&hist, d("2026-01-03")).unwrap().t, day("2026-01-03"));
        // no candle that day (yet): the day before
        assert_eq!(trade_point(&hist, d("2026-01-04")).unwrap().t, day("2026-01-03"));
        assert_eq!(trade_point(&hist, d("2026-01-09")).unwrap().t, day("2026-01-05"));
        assert!(trade_point(&hist, d("2026-01-01")).is_none());
        let mut t = tr(1, "2026-01-03", Side::Sell, 0.004, 58000.0, 0.58);
        t.time = "18:40".into();
        t.note = "took some off".into();
        assert_eq!(trade_label(&t), "3 Jan 2026 18:40: Sell 0.004 BTC at € 58,000 (€ 232.00 − € 0.58 fee) · took some off");
    }

    #[test]
    fn numbers_as_people_type_them() {
        assert_eq!(parse_num("55942"), Some(55942.0));
        assert_eq!(parse_num("55,942.10"), Some(55942.1));
        assert_eq!(parse_num("55.942,10"), Some(55942.1));
        assert_eq!(parse_num("55,942"), Some(55942.0));
        assert_eq!(parse_num("0,123"), Some(0.123));
        assert_eq!(parse_num("0,0123"), Some(0.0123));
        assert_eq!(parse_num("12,5"), Some(12.5));
        assert_eq!(parse_num("€ 100"), Some(100.0));
        assert_eq!(parse_num("1 234,56"), Some(1234.56));
        assert_eq!(parse_num(""), None);
        assert_eq!(parse_num("abc"), None);
        assert_eq!(parse_num("-5"), None);
        assert_eq!(parse_price("60.000"), Some(60000.0));
        assert_eq!(parse_price("1.234.567"), Some(1234567.0));
        assert_eq!(parse_price("55942.5"), Some(55942.5));
        assert_eq!(parse_price("0.123"), Some(0.123));
        assert_eq!(parse_price("€ 60,000"), Some(60000.0));
        assert_eq!(parse_num_comma("1,234"), Some(1.234));
        assert_eq!(parse_num_comma("55.942,10"), Some(55942.1));
        assert_eq!(parse_num_comma("1.234.567"), Some(1234567.0));
        assert_eq!(parse_num_comma("1.500"), Some(1500.0));
        // a decimal dot in a decimal-comma file all the same
        assert_eq!(parse_num_comma("0.5"), Some(0.5));
        assert_eq!(parse_num_comma("52000.5"), Some(52000.5));
        assert_eq!(parse_num_comma("52,000.50"), Some(52000.5));
        assert_eq!(parse_num_comma("1.234.567,5"), Some(1234567.5));
        assert_eq!(parse_num_comma("1,2,3"), None);
        assert_eq!(money0(-300.0), "−€ 300");
        assert_eq!(money_in(Quote::Usd, -3.1), "−$ 3.10");
        assert_eq!(money_in(Quote::Usd, 55942.1), "$ 55,942.10");
        assert_eq!(parse_price("$ 60,000"), Some(60000.0));
        assert_eq!(money(55942.1), "€ 55,942.10");
        assert_eq!(money(-3.1), "−€ 3.10");
        assert_eq!(money(-0.001), "€ 0.00");
        assert_eq!(money_signed(1234.5), "+€ 1,234.50");
        assert_eq!(money0(999.6), "€ 1,000");
        assert_eq!(btc(0.0123), "0.0123");
        assert_eq!(btc(1.0), "1");
        assert_eq!(pct_signed(-1.234), "−1.23 %");
    }

    #[test]
    fn form_date_follows_today_until_typed() {
        let mut f = Form::fresh();
        f.date = "2026-01-01".into();
        f.auto_date = Some("2026-01-01".into()); // filled in on an older day
        let before = Local::now().date_naive().format("%Y-%m-%d").to_string();
        f.follow_today();
        // (the date is read again after: midnight can fall between the two reads)
        assert!(f.date == before || f.date == Local::now().date_naive().format("%Y-%m-%d").to_string(), "{}", f.date);
        // typed by the user: kept, also on later days
        f.date = "2025-05-05".into();
        f.follow_today();
        assert_eq!((f.date.as_str(), f.auto_date.is_none()), ("2025-05-05", true));
        f.follow_today();
        assert_eq!(f.date, "2025-05-05");
    }

    #[test]
    fn a_btc_amount_is_taken_to_the_satoshi() {
        let f = |a: &str| Form { price: "50000".into(), amount: a.into(), ..Form::fresh() }.amounts().map(|x| x.0);
        assert_eq!(f("0.000000001"), None, "under half a satoshi is no trade");
        assert_eq!(f("0.123456789"), Some(0.12345679));
        assert_eq!(f("0.5"), Some(0.5));
    }

    #[test]
    fn form_reads_a_euro_total() {
        let f = Form {
            side: Side::Buy,
            date: "27/11/2026".into(),
            time: "9.30".into(),
            price: "50.000,00".into(),
            by_total: true,
            amount: "100".into(),
            fee: "0,25".into(),
            note: " dca ".into(),
            auto_date: None,
        };
        let t = f.trade(3).unwrap();
        assert_eq!(t.date, d("2026-11-27"));
        assert_eq!(t.time, "09:30");
        assert!((t.amount - 0.002).abs() < 1e-12);
        assert_eq!((t.price, t.fee, t.note.as_str()), (50000.0, 0.25, "dca"));
        let bad = Form { price: "x".into(), ..Form::fresh() };
        assert!(bad.trade(1).is_err());
        // a dot-grouped total is 1,500, a BTC amount "1.500" is 1.5
        let total = Form { amount: "1.500".into(), price: "60.000".into(), ..f };
        assert!((total.trade(4).unwrap().amount - 0.025).abs() < 1e-12);
        let btc = Form { by_total: false, ..total };
        assert!((btc.trade(5).unwrap().amount - 1.5).abs() < 1e-12);
        // a total that overflows to infinity is refused, not saved as null
        let huge = Form { by_total: true, amount: "1e308".into(), price: "0.001".into(), ..Form::fresh() };
        assert!(huge.trade(6).is_err());
        // a fee typo above what the trade is worth would make the cost NaN
        let fee = Form { date: "27/11/2026".into(), price: "60000".into(), amount: "0.1".into(), fee: "1e308".into(), ..Form::fresh() };
        assert!(fee.trade(7).is_err());
        // a fee of "1,125" is a euro and a bit, not 1125 as a price would read
        let small = Form { date: "27/11/2026".into(), price: "60000".into(), amount: "0.5".into(), fee: "1,125".into(), ..Form::fresh() };
        assert!((small.trade(8).unwrap().fee - 1.125).abs() < 1e-12);
    }

    #[test]
    fn alerts_fire_once_in_their_direction() {
        let up = Alert::new(1, 60000.0, 55000.0);
        assert!(up.above);
        assert!(!up.hit(59999.0));
        assert!(up.hit(60000.0) && up.hit(61000.0));
        let down = Alert::new(2, 50000.0, 55000.0);
        assert!(!down.above && !down.hit(50001.0) && down.hit(49000.0));
        let mut fired = up.clone();
        fired.fired_at = Some(Local::now());
        assert!(!fired.armed() && !fired.hit(70000.0));
        // a book from 0.15 without alerts still loads
        let b: Book = serde_json::from_str(r#"{"version":1,"trades":[],"next_id":1}"#).unwrap();
        assert!(b.alerts.is_empty());
        let mut b = b;
        b.alerts.push(fired);
        let back: Book = serde_json::from_str(&serde_json::to_string(&b).unwrap()).unwrap();
        assert_eq!(back.alerts, b.alerts);
    }

    #[test]
    fn alert_targets_as_typed() {
        let now = Some(50000.0);
        assert_eq!(parse_alert("60000", now), Ok(60000.0));
        assert_eq!(parse_alert("€ 60,000", now), Ok(60000.0));
        assert_eq!(parse_alert("+10%", now), Ok(55000.0));
        assert_eq!(parse_alert("10 %", now), Ok(55000.0));
        assert_eq!(parse_alert("-5%", now), Ok(47500.0));
        assert_eq!(parse_alert("−2,5%", now), Ok(48750.0));
        assert!(parse_alert("-100%", now).is_err());
        assert!(parse_alert("+5%", None).is_err());
        // rounds to € 0.00: could never fire
        assert!(parse_alert("-99.999999%", now).is_err());
        assert!(parse_alert("1e306%", now).is_err()); // infinity
        assert!(parse_alert("+0.00001%", now).is_err()); // rounds to the price now
        assert!(parse_alert("50000", now).is_err());
        assert!(parse_alert("abc", now).is_err());
    }

    #[test]
    fn chime_is_a_soft_short_wav() {
        let w = chime_wav(true);
        assert_eq!(&w[..4], b"RIFF");
        assert_eq!(&w[8..16], b"WAVEfmt ");
        let data = u32::from_le_bytes(w[40..44].try_into().unwrap()) as usize;
        assert_eq!(w.len(), 44 + data);
        let secs = data as f32 / 2.0 / 48_000.0;
        assert!(secs > 0.4 && secs < 0.8, "{secs}");
        let peak = w[44..].chunks(2).map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs()).max().unwrap();
        assert!(peak < 12_000, "{peak}"); // at most ~35 % of full scale, before the volume
        // starts and ends silent: no click
        assert_eq!(i16::from_le_bytes([w[44], w[45]]), 0);
        assert_ne!(chime_wav(true), chime_wav(false));
    }

    #[test]
    fn chime_goes_to_the_analog_output() {
        let list = "60\talsa_output.pci-0000_0a_00.1.hdmi-stereo-extra1\tPipeWire\ts32le 2ch 48000Hz\tSUSPENDED\n\
61\talsa_output.pci-0000_0d_00.4.analog-stereo\tPipeWire\ts32le 2ch 48000Hz\tRUNNING\n\
6703\tvirtual_sink\tPipeWire\tfloat32le 2ch 48000Hz\tRUNNING\n";
        assert_eq!(pick_analog(list).as_deref(), Some("alsa_output.pci-0000_0d_00.4.analog-stereo"));
        assert_eq!(pick_analog("6703\tvirtual_sink\tPipeWire\tx\tIDLE\n"), None);
        assert_eq!(
            paplay_args("/run/a.wav", 0.25, Some("snk")),
            ["--volume=16384", "--device=snk", "/run/a.wav"]
        );
        assert_eq!(paplay_args("/run/a.wav", 2.0, None), ["--volume=65536", "/run/a.wav"]);
    }

    #[test]
    fn untimed_sell_comes_after_same_day_buys() {
        let d = NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        let t = |id, side, time: &str| Trade {
            id,
            date: d,
            time: time.into(),
            side,
            amount: 0.01,
            price: 50000.0,
            fee: 0.0,
            note: String::new(),
            ext_id: String::new(),
        };
        let book = Book { trades: vec![t(1, Side::Sell, ""), t(2, Side::Buy, "10:00"), t(3, Side::Buy, "")], ..Default::default() };
        let ids: Vec<u64> = book.sorted().iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![3, 2, 1]);
    }

    #[test]
    fn an_old_portfolio_file_gets_kraken_and_euro() {
        let b: Book = serde_json::from_str(r#"{"version":1,"trades":[],"next_id":1,"alerts":[],"next_alert":1}"#).unwrap();
        assert_eq!((b.source, b.currency), (Exchange::Kraken, Quote::Eur));
        assert_eq!(b.price_source(), Exchange::Kraken);
        // a source without a market in the log's currency asks one that has it
        let b = Book { source: Exchange::Bitvavo, currency: Quote::Usd, ..Default::default() };
        assert!(b.price_source().has(Quote::Usd));
        let b: Book = serde_json::from_str(r#"{"source":"Coinbase","currency":"Usd"}"#).unwrap();
        assert_eq!((b.price_source(), b.currency), (Exchange::Coinbase, Quote::Usd));
        assert_ne!(Book::default().feed_key(), b.feed_key(), "a change of source fetches anew");
    }
}