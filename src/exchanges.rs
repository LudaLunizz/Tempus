// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Where the BTC price comes from: the public market data of a choice of exchanges, in
//! euro or US dollar. Only the market name goes out (no account, no API key, no orders);
//! which exchange is asked is a setting of the Portfolio page.
//!
//! Every source answers the same two questions: the ticker (last price and the day's
//! range) and the candles in a time window. The windows let the follow-up fetch its
//! daily prices back to the first trade in blocks, whatever the exchange's page size;
//! two sources only keep their recent history (see [`Exchange::history_limit`]).

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};

/// The currency the trade log and the price are in.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default, Hash)]
pub enum Quote {
    #[default]
    Eur,
    Usd,
}

impl Quote {
    pub const ALL: [Quote; 2] = [Quote::Eur, Quote::Usd];

    pub fn code(self) -> &'static str {
        match self {
            Quote::Eur => "EUR",
            Quote::Usd => "USD",
        }
    }

    pub fn symbol(self) -> &'static str {
        match self {
            Quote::Eur => "€",
            Quote::Usd => "$",
        }
    }

    /// "BTC-EUR": how the market is shown.
    pub fn market(self) -> String {
        format!("BTC-{}", self.code())
    }

    /// The quote currency of a cell ("EUR", "eur", "ZEUR", "USD", "ZUSD").
    pub fn from_code(s: &str) -> Option<Quote> {
        match s.trim().to_uppercase().as_str() {
            "EUR" | "ZEUR" => Some(Quote::Eur),
            "USD" | "ZUSD" => Some(Quote::Usd),
            _ => None,
        }
    }
}

/// A price source. In alphabetical order on screen; Kraken is asked when none is picked.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default, Hash)]
pub enum Exchange {
    Binance,
    BinanceUs,
    Bitstamp,
    Bitvavo,
    Bybit,
    Coinbase,
    CryptoCom,
    Gemini,
    #[default]
    Kraken,
    Okx,
}

/// A candle interval.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Iv {
    M15,
    H1,
    H4,
    H6,
    D1,
}

impl Iv {
    pub fn ms(self) -> i64 {
        const M: i64 = 60_000;
        match self {
            Iv::M15 => 15 * M,
            Iv::H1 => 60 * M,
            Iv::H4 => 240 * M,
            Iv::H6 => 360 * M,
            Iv::D1 => 1440 * M,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Ticker {
    /// Price of the last trade.
    pub last: f64,
    /// The price at the start of the change shown: 24 hours ago, or at 00:00 UTC for a
    /// source that only gives the day's open (`open_is_today`).
    pub open: Option<f64>,
    pub open_is_today: bool,
    pub high: Option<f64>,
    pub low: Option<f64>,
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    /// BTC traded in the last 24 hours.
    pub volume: Option<f64>,
}

impl Ticker {
    pub fn change_pct(&self) -> Option<f64> {
        self.open
            .filter(|o| *o > 0.0)
            .map(|o| (self.last - o) / o * 100.0)
    }

    /// The label of [`Ticker::change_pct`].
    pub fn change_label(&self) -> &'static str {
        if self.open_is_today { "today" } else { "24 h" }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Candle {
    /// Start of the candle, ms since 1970 (UTC).
    pub t: i64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
}

/// Exchanges send numbers as strings ("55942") or as numbers; a missing one is `null`.
fn num(v: &serde_json::Value) -> Option<f64> {
    match v {
        serde_json::Value::String(s) => s.trim().parse().ok(),
        serde_json::Value::Number(n) => n.as_f64(),
        _ => None,
    }
    .filter(|x: &f64| x.is_finite())
}

/// A time stamp as a number or a string of digits.
fn int(v: &serde_json::Value) -> Option<i64> {
    match v {
        serde_json::Value::String(s) => s.trim().parse().ok(),
        serde_json::Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        _ => None,
    }
}

fn json(text: &str, who: &str) -> Result<serde_json::Value, String> {
    serde_json::from_str(text).map_err(|e| format!("bad answer from {who}: {e}"))
}

/// Oldest first, one candle per start time, only those in `[from, to]`.
fn tidy(mut v: Vec<Candle>, from: i64, to: i64) -> Vec<Candle> {
    v.retain(|c| c.t >= from && c.t <= to && c.close > 0.0);
    v.sort_by_key(|c| c.t);
    v.dedup_by_key(|c| c.t);
    v
}

/// `[t, o, h, l, c, ...]` rows (time in ms, or in seconds with `secs`).
fn ohlc_rows(rows: &[serde_json::Value], secs: bool) -> Vec<Candle> {
    rows.iter()
        .filter_map(|r| {
            let r = r.as_array()?;
            let t = int(r.first()?)?;
            Some(Candle {
                t: if secs { t.checked_mul(1000)? } else { t },
                high: num(r.get(2)?)?,
                low: num(r.get(3)?)?,
                close: num(r.get(4)?)?,
            })
        })
        .collect()
}

fn iso(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

impl Exchange {
    pub const ALL: [Exchange; 10] = [
        Exchange::Binance,
        Exchange::BinanceUs,
        Exchange::Bitstamp,
        Exchange::Bitvavo,
        Exchange::Bybit,
        Exchange::Coinbase,
        Exchange::CryptoCom,
        Exchange::Gemini,
        Exchange::Kraken,
        Exchange::Okx,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Exchange::Binance => "Binance",
            Exchange::BinanceUs => "Binance.US",
            Exchange::Bitstamp => "Bitstamp",
            Exchange::Bitvavo => "Bitvavo",
            Exchange::Bybit => "Bybit",
            Exchange::Coinbase => "Coinbase",
            Exchange::CryptoCom => "Crypto.com",
            Exchange::Gemini => "Gemini",
            Exchange::Kraken => "Kraken",
            Exchange::Okx => "OKX",
        }
    }

    /// The currencies it has a liquid BTC market in. Left out on purpose: Gemini's
    /// BTC-EUR (hardly traded, its price runs off), OKX and Bybit in dollars (only
    /// stable coins, or a thin book), Binance in dollars (Binance.US has it).
    pub fn quotes(self) -> &'static [Quote] {
        use Quote::*;
        match self {
            Exchange::Binance | Exchange::Bitvavo | Exchange::Bybit | Exchange::Okx => &[Eur],
            Exchange::BinanceUs | Exchange::Gemini => &[Usd],
            Exchange::Bitstamp | Exchange::Coinbase | Exchange::CryptoCom | Exchange::Kraken => &[Eur, Usd],
        }
    }

    pub fn has(self, q: Quote) -> bool {
        self.quotes().contains(&q)
    }

    /// Kraken (it has both currencies), for a log whose currency the picked source does
    /// not have.
    pub fn fallback(self, q: Quote) -> Exchange {
        if self.has(q) { self } else { Exchange::Kraken }
    }

    /// The interval it has nearest to `want` (two have 6 hours instead of 4).
    pub fn interval(self, want: Iv) -> Iv {
        match (self, want) {
            (Exchange::Coinbase | Exchange::Gemini, Iv::H4) => Iv::H6,
            (_, w) => w,
        }
    }

    /// Candles per request, for the windows of [`Exchange::window`].
    pub fn page(self) -> usize {
        match self {
            Exchange::Bitvavo => 1440,
            Exchange::Binance | Exchange::BinanceUs | Exchange::Bitstamp | Exchange::Bybit => 1000,
            Exchange::Kraken => 720,
            Exchange::Coinbase | Exchange::CryptoCom => 300,
            // its candles URL has no time window: one answer of 360 days, so one page
            Exchange::Gemini => 360,
            Exchange::Okx => 100,
        }
    }

    /// How far back it keeps candles, in candles of the interval asked, when that is
    /// not the whole history: Kraken hands out its newest 720, Gemini a fixed recent set.
    pub fn history_limit(self) -> Option<usize> {
        match self {
            Exchange::Kraken => Some(720),
            Exchange::Gemini => Some(360),
            _ => None,
        }
    }

    fn pair(self, q: Quote) -> String {
        let c = q.code();
        match self {
            Exchange::Binance | Exchange::BinanceUs | Exchange::Bybit => format!("BTC{c}"),
            Exchange::Bitstamp | Exchange::Gemini => format!("btc{}", c.to_lowercase()),
            Exchange::Bitvavo | Exchange::Coinbase | Exchange::Okx => format!("BTC-{c}"),
            Exchange::CryptoCom => format!("BTC_{c}"),
            Exchange::Kraken => format!("XBT{c}"),
        }
    }

    fn ticker_url(self, q: Quote) -> String {
        let p = self.pair(q);
        match self {
            Exchange::Binance => format!("https://api.binance.com/api/v3/ticker/24hr?symbol={p}"),
            Exchange::BinanceUs => format!("https://api.binance.us/api/v3/ticker/24hr?symbol={p}"),
            Exchange::Bitstamp => format!("https://www.bitstamp.net/api/v2/ticker/{p}/"),
            Exchange::Bitvavo => format!("https://api.bitvavo.com/v2/ticker/24h?market={p}"),
            Exchange::Bybit => format!("https://api.bybit.com/v5/market/tickers?category=spot&symbol={p}"),
            Exchange::Coinbase => format!("https://api.exchange.coinbase.com/products/{p}/stats"),
            Exchange::CryptoCom => {
                format!("https://api.crypto.com/exchange/v1/public/get-tickers?instrument_name={p}")
            }
            Exchange::Gemini => format!("https://api.gemini.com/v2/ticker/{p}"),
            Exchange::Kraken => format!("https://api.kraken.com/0/public/Ticker?pair={p}"),
            Exchange::Okx => format!("https://www.okx.com/api/v5/market/ticker?instId={p}"),
        }
    }

    /// The candles of `[from, to]` (ms): one request, at most [`Exchange::page`] of them.
    fn window_url(self, q: Quote, iv: Iv, from: i64, to: i64) -> String {
        let p = self.pair(q);
        let n = self.page();
        let iv = self.interval(iv);
        let (s, e) = (from.div_euclid(1000), to.div_euclid(1000));
        match self {
            Exchange::Binance | Exchange::BinanceUs => {
                let host = if self == Exchange::Binance { "api.binance.com" } else { "api.binance.us" };
                let i = match iv {
                    Iv::M15 => "15m",
                    Iv::H1 => "1h",
                    Iv::H4 => "4h",
                    Iv::H6 => "6h",
                    Iv::D1 => "1d",
                };
                format!("https://{host}/api/v3/klines?symbol={p}&interval={i}&limit={n}&startTime={from}&endTime={to}")
            }
            Exchange::Bitstamp => {
                let step = iv.ms() / 1000;
                format!("https://www.bitstamp.net/api/v2/ohlc/{p}/?step={step}&limit={n}&start={s}&end={e}")
            }
            Exchange::Bitvavo => {
                let i = match iv {
                    Iv::M15 => "15m",
                    Iv::H1 => "1h",
                    Iv::H4 => "4h",
                    Iv::H6 => "6h",
                    Iv::D1 => "1d",
                };
                format!("https://api.bitvavo.com/v2/{p}/candles?interval={i}&limit={n}&start={from}&end={to}")
            }
            Exchange::Bybit => {
                let i = match iv {
                    Iv::M15 => "15",
                    Iv::H1 => "60",
                    Iv::H4 => "240",
                    Iv::H6 => "360",
                    Iv::D1 => "D",
                };
                format!(
                    "https://api.bybit.com/v5/market/kline?category=spot&symbol={p}&interval={i}&limit={n}&start={from}&end={to}"
                )
            }
            Exchange::Coinbase => {
                let g = iv.ms() / 1000;
                format!(
                    "https://api.exchange.coinbase.com/products/{p}/candles?granularity={g}&start={}&end={}",
                    iso(from),
                    iso(to)
                )
            }
            Exchange::CryptoCom => {
                let i = match iv {
                    Iv::M15 => "15m",
                    Iv::H1 => "1h",
                    Iv::H4 => "4h",
                    Iv::H6 => "6h",
                    Iv::D1 => "1D",
                };
                format!(
                    "https://api.crypto.com/exchange/v1/public/get-candlestick?instrument_name={p}&timeframe={i}&count={n}&start_ts={from}&end_ts={to}"
                )
            }
            Exchange::Gemini => {
                let i = match iv {
                    Iv::M15 => "15m",
                    Iv::H1 => "1hr",
                    Iv::H4 | Iv::H6 => "6hr",
                    Iv::D1 => "1day",
                };
                format!("https://api.gemini.com/v2/candles/{p}/{i}")
            }
            Exchange::Kraken => {
                let i = iv.ms() / 60_000;
                // `since` is exclusive
                format!("https://api.kraken.com/0/public/OHLC?pair={p}&interval={i}&since={}", s - 1)
            }
            Exchange::Okx => {
                let i = match iv {
                    Iv::M15 => "15m",
                    Iv::H1 => "1H",
                    Iv::H4 => "4H",
                    Iv::H6 => "6Hutc",
                    Iv::D1 => "1Dutc",
                };
                // `after`: older than; `before`: newer than
                format!(
                    "https://www.okx.com/api/v5/market/history-candles?instId={p}&bar={i}&limit={n}&after={}&before={}",
                    to + 1,
                    from - 1
                )
            }
        }
    }

    /// The error message in an answer, in this source's own form.
    fn api_error(self, v: &serde_json::Value) -> Option<String> {
        let s = |k: &str| v.get(k).and_then(|m| m.as_str()).map(str::to_owned);
        let coded = |code: &str, msg: &str| {
            v.get(code).and_then(int).is_some_and(|c| c != 0).then(|| s(msg).unwrap_or_else(|| "error".into()))
        };
        match self {
            Exchange::Binance | Exchange::BinanceUs => s("msg"),
            Exchange::Bitvavo => s("error"),
            Exchange::Coinbase | Exchange::Gemini => s("message"),
            Exchange::Bybit => coded("retCode", "retMsg"),
            Exchange::CryptoCom => coded("code", "message"),
            Exchange::Okx => coded("code", "msg"),
            Exchange::Kraken => v
                .get("error")
                .and_then(|e| e.as_array())
                .and_then(|e| e.first())
                .map(|e| e.as_str().unwrap_or("error").to_owned()),
            // its candles answer is checked where its rows are read
            Exchange::Bitstamp => None,
        }
    }

    pub fn parse_ticker(self, text: &str) -> Result<Ticker, String> {
        let who = self.name();
        let v = json(text, who)?;
        if let Some(m) = self.api_error(&v) {
            return Err(format!("{who}: {m}"));
        }
        let f = |o: &serde_json::Value, k: &str| o.get(k).and_then(num);
        let mut t = Ticker { last: 0.0, open: None, open_is_today: false, high: None, low: None, bid: None, ask: None, volume: None };
        match self {
            Exchange::Binance | Exchange::BinanceUs => {
                t.last = f(&v, "lastPrice").unwrap_or(0.0);
                t.open = f(&v, "openPrice");
                t.high = f(&v, "highPrice");
                t.low = f(&v, "lowPrice");
                t.bid = f(&v, "bidPrice");
                t.ask = f(&v, "askPrice");
                t.volume = f(&v, "volume");
            }
            Exchange::Bitstamp => {
                t.last = f(&v, "last").unwrap_or(0.0);
                t.open = f(&v, "open_24").or_else(|| f(&v, "open"));
                // "open" is the first price of the UTC day, not of 24 h ago
                t.open_is_today = f(&v, "open_24").is_none();
                t.high = f(&v, "high");
                t.low = f(&v, "low");
                t.bid = f(&v, "bid");
                t.ask = f(&v, "ask");
                t.volume = f(&v, "volume");
            }
            Exchange::Bitvavo => {
                t.last = f(&v, "last").unwrap_or(0.0);
                t.open = f(&v, "open");
                t.high = f(&v, "high");
                t.low = f(&v, "low");
                t.bid = f(&v, "bid");
                t.ask = f(&v, "ask");
                t.volume = f(&v, "volume");
            }
            Exchange::Bybit => {
                let o = v.pointer("/result/list/0").ok_or(format!("{who} sent no ticker"))?;
                t.last = f(o, "lastPrice").unwrap_or(0.0);
                t.open = f(o, "prevPrice24h");
                t.high = f(o, "highPrice24h");
                t.low = f(o, "lowPrice24h");
                t.bid = f(o, "bid1Price");
                t.ask = f(o, "ask1Price");
                t.volume = f(o, "volume24h");
            }
            Exchange::Coinbase => {
                t.last = f(&v, "last").unwrap_or(0.0);
                t.open = f(&v, "open");
                t.high = f(&v, "high");
                t.low = f(&v, "low");
                t.volume = f(&v, "volume");
            }
            Exchange::CryptoCom => {
                let o = v.pointer("/result/data/0").ok_or(format!("{who} sent no ticker"))?;
                t.last = f(o, "a").unwrap_or(0.0);
                // only the 24 h change as a fraction ("0.0058"): the open from that
                t.open = f(o, "c").filter(|c| *c > -1.0).map(|c| t.last / (1.0 + c));
                t.high = f(o, "h");
                t.low = f(o, "l");
                t.bid = f(o, "b");
                t.ask = f(o, "k");
                t.volume = f(o, "v");
            }
            Exchange::Gemini => {
                t.last = f(&v, "close").unwrap_or(0.0);
                t.open = f(&v, "open");
                t.high = f(&v, "high");
                t.low = f(&v, "low");
                t.bid = f(&v, "bid");
                t.ask = f(&v, "ask");
            }
            Exchange::Kraken => {
                let o = v
                    .get("result")
                    .and_then(|r| r.as_object())
                    .and_then(|r| r.values().next())
                    .ok_or(format!("{who} sent no ticker"))?;
                let at = |k: &str, i: usize| o.get(k).and_then(|a| a.get(i)).and_then(num);
                t.last = at("c", 0).unwrap_or(0.0);
                // Kraken gives the open of the UTC day, not of 24 hours ago
                t.open = o.get("o").and_then(num);
                t.open_is_today = true;
                t.high = at("h", 1);
                t.low = at("l", 1);
                t.bid = at("b", 0);
                t.ask = at("a", 0);
                t.volume = at("v", 1);
            }
            Exchange::Okx => {
                let o = v.pointer("/data/0").ok_or(format!("{who} sent no ticker"))?;
                t.last = f(o, "last").unwrap_or(0.0);
                t.open = f(o, "open24h");
                t.high = f(o, "high24h");
                t.low = f(o, "low24h");
                t.bid = f(o, "bidPx");
                t.ask = f(o, "askPx");
                t.volume = f(o, "vol24h");
            }
        }
        if t.last > 0.0 { Ok(t) } else { Err(format!("{who} sent no last price")) }
    }

    /// The candles of an answer to [`Exchange::window_url`], all of them (not cut to the
    /// window yet).
    pub fn parse_candles(self, text: &str) -> Result<Vec<Candle>, String> {
        let who = self.name();
        let v = json(text, who)?;
        if let Some(m) = self.api_error(&v) {
            return Err(format!("{who}: {m}"));
        }
        let bad = || format!("bad candles from {who}");
        let out = match self {
            Exchange::Binance | Exchange::BinanceUs | Exchange::Bitvavo | Exchange::Gemini => {
                ohlc_rows(v.as_array().ok_or_else(bad)?, /* secs = */ false)
            }
            Exchange::Bitstamp => {
                let rows = v.pointer("/data/ohlc").and_then(|r| r.as_array()).ok_or_else(|| {
                    v.get("errors")
                        .or_else(|| v.get("reason"))
                        .map_or_else(bad, |e| format!("{who}: {e}"))
                })?;
                rows.iter()
                    .filter_map(|r| {
                        Some(Candle {
                            t: int(r.get("timestamp")?)?.checked_mul(1000)?,
                            high: num(r.get("high")?)?,
                            low: num(r.get("low")?)?,
                            close: num(r.get("close")?)?,
                        })
                    })
                    .collect()
            }
            Exchange::Bybit => {
                ohlc_rows(v.pointer("/result/list").and_then(|r| r.as_array()).ok_or_else(bad)?, /* secs = */ false)
            }
            Exchange::Coinbase => {
                // lint-allow(commented-out-code): this is the row layout of the API answer, not code
                // [time (s), low, high, open, close, volume]
                v.as_array()
                    .ok_or_else(bad)?
                    .iter()
                    .filter_map(|r| {
                        let r = r.as_array()?;
                        Some(Candle {
                            t: int(r.first()?)?.checked_mul(1000)?,
                            low: num(r.get(1)?)?,
                            high: num(r.get(2)?)?,
                            close: num(r.get(4)?)?,
                        })
                    })
                    .collect()
            }
            Exchange::CryptoCom => {
                v.pointer("/result/data")
                    .and_then(|r| r.as_array())
                    .ok_or_else(bad)?
                    .iter()
                    .filter_map(|r| {
                        Some(Candle {
                            t: int(r.get("t")?)?,
                            high: num(r.get("h")?)?,
                            low: num(r.get("l")?)?,
                            close: num(r.get("c")?)?,
                        })
                    })
                    .collect()
            }
            Exchange::Kraken => {
                let rows = v
                    .get("result")
                    .and_then(|r| r.as_object())
                    .and_then(|r| r.iter().find(|(k, _)| *k != "last").map(|(_, v)| v))
                    .and_then(|r| r.as_array())
                    .ok_or_else(bad)?;
                ohlc_rows(rows, /* secs = */ true)
            }
            Exchange::Okx => {
                ohlc_rows(v.get("data").and_then(|r| r.as_array()).ok_or_else(bad)?, /* secs = */ false)
            }
        };
        Ok(out)
    }

    pub fn ticker(self, q: Quote) -> Result<Ticker, String> {
        self.parse_ticker(&crate::feeds::get(&self.ticker_url(q))?)
    }

    /// The candles of `[from, to]` (ms), oldest first: one request.
    pub fn window(self, q: Quote, iv: Iv, from: i64, to: i64) -> Result<Vec<Candle>, String> {
        let got = self.parse_candles(&crate::feeds::get(&self.window_url(q, iv, from, to))?)?;
        Ok(tidy(got, from - self.interval(iv).ms() + 1, to))
    }

    /// The newest `n` candles of about `iv` (the source's nearest interval; for a 6-hour
    /// one fewer, so the same time is covered).
    pub fn recent(self, q: Quote, iv: Iv, n: usize, now_ms: i64) -> Result<Vec<Candle>, String> {
        let real = self.interval(iv);
        let n = (n as i64 * iv.ms() / real.ms()).max(1) as usize;
        let n = self.history_limit().map_or(n, |h| n.min(h));
        let from = now_ms - n as i64 * real.ms();
        // more than a page (OKX's Week, a 300-candle source's Year): several windows
        let mut v = page_back(from, now_ms, real.ms(), self.page(), &[], |f, t| self.window(q, iv, f, t))?;
        let cut = v.len().saturating_sub(n);
        v.drain(..cut);
        Ok(v)
    }

    /// Daily candles from `first_ms` up to `now_ms`, in windows of a page going back in
    /// time. `old`: the series held now, which fills in the older days when a later
    /// window fails. A source with a [`history_limit`](Exchange::history_limit) gives
    /// what it keeps; the follow-up then starts there.
    pub fn daily_since(self, q: Quote, first_ms: i64, now_ms: i64, old: Option<Vec<Candle>>) -> Result<Vec<Candle>, String> {
        let first = match self.history_limit() {
            Some(n) => first_ms.max(now_ms - (n as i64 - 1) * DAY_MS),
            None => first_ms,
        };
        page_back(first, now_ms, DAY_MS, self.page(), old.as_deref().unwrap_or_default(), |from, to| {
            self.window(q, Iv::D1, from, to)
        })
    }
}

const DAY_MS: i64 = 86_400_000;

/// The paging of [`Exchange::daily_since`] and [`Exchange::recent`], with the fetch of
/// one window passed in (for the tests): windows of `page` candles of `step` ms from
/// `now_ms` back to `first_ms`.
pub(crate) fn page_back(
    first_ms: i64,
    now_ms: i64,
    step: i64,
    page: usize,
    old: &[Candle],
    mut get: impl FnMut(i64, i64) -> Result<Vec<Candle>, String>,
) -> Result<Vec<Candle>, String> {
    let first = first_ms.div_euclid(step) * step;
    let span = (page.max(2) as i64 - 1) * step;
    let mut all: Vec<Candle> = Vec::new();
    let mut to = now_ms;
    // 60 windows: over 16 years at the smallest page (100); a stop for a source that
    // never gets older
    for _ in 0..60 {
        let from = (to - span).max(first);
        // a later window that fails (rate limit, a time out): keep what came in, with
        // the older days of the series held now (else a full history would shrink to
        // its newest window until the next refresh); only a failed first one is an error
        let block = match get(from, to) {
            Ok(b) => b,
            Err(e) if all.is_empty() => return Err(e),
            Err(e) => {
                // the held series must reach back to the first trade, else this answer
                // is short: an error, so the feed keeps what it has and tries again soon
                if !old.iter().any(|c| c.t <= first + step) {
                    return Err(format!("only part of the price history came in ({e})"));
                }
                let got_from = all.iter().map(|c| c.t).min().unwrap_or(i64::MAX);
                all.extend(old.iter().filter(|c| c.t >= first && c.t < got_from).cloned());
                break;
            }
        };
        let oldest = block.iter().map(|c| c.t).min();
        all.extend(block);
        // done at the first trade; and when the market's history starts later than
        // this window (nothing older to fetch)
        if from <= first || oldest.is_none_or(|o| o > from + step) {
            break;
        }
        to = from - 1;
    }
    all.sort_by_key(|c| c.t);
    all.dedup_by_key(|c| c.t);
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_in_seconds_that_overflows_is_left_out() {
        // seconds * 1000 overflowed i64: a panic with overflow checks on
        let rows: Vec<serde_json::Value> = serde_json::from_str(r#"[[9223372036854775807,"1","2","1","2","3"],[1700000000,"1","2","1","2","3"]]"#).unwrap();
        let c = ohlc_rows(&rows, true);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].t, 1_700_000_000_000);
    }

    #[test]
    fn every_source_has_a_market_and_kraken_is_the_default() {
        assert_eq!(Exchange::default(), Exchange::Kraken);
        for e in Exchange::ALL {
            assert!(!e.quotes().is_empty(), "{e:?}");
            for q in Quote::ALL {
                assert!(e.fallback(q).has(q), "{e:?} {q:?}");
            }
        }
        // in alphabetical order on screen
        let names: Vec<String> = Exchange::ALL.iter().map(|e| e.name().to_lowercase()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
    }

    #[test]
    fn tickers_of_every_source() {
        let cases: [(Exchange, &str, f64, Option<f64>); 10] = [
            (
                Exchange::Binance,
                r#"{"symbol":"BTCEUR","lastPrice":"54805.93000000","openPrice":"54446.96000000","highPrice":"55761.41","lowPrice":"53278.00","bidPrice":"54819.81","askPrice":"54819.82","volume":"89.9"}"#,
                54805.93,
                Some(54446.96),
            ),
            (
                Exchange::BinanceUs,
                r#"{"symbol":"BTCUSD","lastPrice":"59860.93","openPrice":"59495.65","highPrice":"60939.36","lowPrice":"58208.16","volume":"83.59"}"#,
                59860.93,
                Some(59495.65),
            ),
            (
                Exchange::Bitstamp,
                r#"{"timestamp":"1796023372","open":"54836.73","high":"55718.73","low":"53292.93","last":"54800.00","volume":"128.97","bid":"54816.80","ask":"54817.01","open_24":"54433.67"}"#,
                54800.0,
                Some(54433.67),
            ),
            (
                Exchange::Bitvavo,
                r#"{"market":"BTC-EUR","open":"55394","high":"56300","low":"55000","last":"55942","volume":"120.5","bid":"55940","ask":"55943"}"#,
                55942.0,
                Some(55394.0),
            ),
            (
                Exchange::Bybit,
                r#"{"retCode":0,"retMsg":"OK","result":{"category":"spot","list":[{"symbol":"BTCEUR","bid1Price":"54761.6","ask1Price":"54796.2","lastPrice":"54793.2","prevPrice24h":"54315","highPrice24h":"55720.9","lowPrice24h":"53250","volume24h":"308.03"}]}}"#,
                54793.2,
                Some(54315.0),
            ),
            (
                Exchange::Coinbase,
                r#"{"open":"54288.32","high":"55720","low":"53280.85","last":"54810.07","volume":"238.67"}"#,
                54810.07,
                Some(54288.32),
            ),
            (
                Exchange::CryptoCom,
                r#"{"id":-1,"method":"public/get-tickers","code":0,"result":{"data":[{"i":"BTC_USD","h":"60943.23","l":"58208.01","a":"60000","v":"6170.37","c":"0.2","b":"59830.15","k":"59830.16","t":1796023386519}]}}"#,
                60000.0,
                Some(50000.0),
            ),
            (
                Exchange::Gemini,
                r#"{"symbol":"BTCUSD","open":"59051.53","high":"60000","low":"58000","close":"59844.64","changes":["1"],"bid":"59838.64","ask":"59838.65"}"#,
                59844.64,
                Some(59051.53),
            ),
            (
                Exchange::Kraken,
                r#"{"error":[],"result":{"XXBTZEUR":{"a":["54815.50000","1","1.000"],"b":["54815.40000","1","1.000"],"c":["54811.20000","0.00009124"],"v":["75.68","534.72"],"p":["55015.9","54471.0"],"t":[4951,22919],"l":["54610.8","53280.0"],"h":["55474.9","55730.0"],"o":"54816.00000"}}}"#,
                54811.2,
                Some(54816.0),
            ),
            (
                Exchange::Okx,
                r#"{"code":"0","data":[{"instType":"SPOT","instId":"BTC-EUR","last":"54792.1","askPx":"54792.1","bidPx":"54792","open24h":"54437.1","high24h":"55731.2","low24h":"53277.9","vol24h":"80.96"}],"msg":""}"#,
                54792.1,
                Some(54437.1),
            ),
        ];
        for (e, text, last, open) in cases {
            let t = e.parse_ticker(text).unwrap_or_else(|err| panic!("{e:?}: {err}"));
            assert_eq!(t.last, last, "{e:?}");
            match (t.open, open) {
                (Some(a), Some(b)) => assert!((a - b).abs() < 1e-6, "{e:?} open {a} != {b}"),
                (a, b) => assert_eq!(a, b, "{e:?}"),
            }
            assert!(t.high.is_some() && t.low.is_some(), "{e:?}");
        }
        assert_eq!(Exchange::Kraken.parse_ticker(cases_kraken_today()).unwrap().change_label(), "today");
        assert_eq!(Exchange::Coinbase.parse_ticker(r#"{"last":"1","open":"1"}"#).unwrap().change_label(), "24 h");
    }

    fn cases_kraken_today() -> &'static str {
        r#"{"error":[],"result":{"XXBTZUSD":{"c":["10","1"],"o":"9"}}}"#
    }

    #[test]
    fn errors_and_empty_prices_are_errors() {
        assert!(Exchange::Kraken.parse_ticker(r#"{"error":["EQuery:Unknown asset pair"]}"#).unwrap_err().contains("Unknown asset pair"));
        assert!(Exchange::Okx.parse_ticker(r#"{"code":"51001","data":[],"msg":"Instrument ID doesn't exist."}"#).unwrap_err().contains("doesn't exist"));
        assert!(Exchange::Bitvavo.parse_ticker(r#"{"errorCode":205,"error":"market parameter is invalid."}"#).is_err());
        assert!(Exchange::Bitvavo.parse_ticker(r#"{"market":"BTC-EUR","last":null}"#).is_err());
        assert!(Exchange::Binance.parse_ticker(r#"{"code":-1121,"msg":"Invalid symbol."}"#).unwrap_err().contains("Invalid symbol"));
        assert!(Exchange::Coinbase.parse_candles(r#"{"message":"granularity too small"}"#).unwrap_err().contains("granularity"));
        assert!(Exchange::Bybit.parse_ticker(r#"{"retCode":10001,"retMsg":"Not supported symbols","result":{}}"#).is_err());
    }

    #[test]
    fn candles_of_every_source_in_the_same_shape() {
        // (source, answer, the first candle's time in ms, its high, low, close)
        let cases: [(Exchange, &str, i64, f64, f64, f64); 10] = [
            (
                Exchange::Binance,
                r#"[[1795996800000,"54815.25","55500.00","54612.93","55286.35","12.3",1796011199999,"678131.3",4608,"6.3","351362.6","0"]]"#,
                1795996800000, 55500.0, 54612.93, 55286.35,
            ),
            (
                Exchange::BinanceUs,
                r#"[[1795996800000,"1","3","0.5","2","1",0,"0",0,"0","0","0"]]"#,
                1795996800000, 3.0, 0.5, 2.0,
            ),
            (
                Exchange::Bitstamp,
                r#"{"data": {"pair": "BTC/USD", "ohlc": [{"timestamp": "1795996800", "open": "59927.23", "high": "60566.38", "low": "59580.00", "close": "60364.53", "volume": "140.9"}]}}"#,
                1795996800000, 60566.38, 59580.0, 60364.53,
            ),
            (Exchange::Bitvavo, r#"[[1795996800000,"1","3","0.5","2","9"]]"#, 1795996800000, 3.0, 0.5, 2.0),
            (
                Exchange::Bybit,
                r#"{"retCode":0,"retMsg":"OK","result":{"category":"spot","symbol":"BTCEUR","list":[["1796011200000","60374.7","60571","59830.1","59859.5","31.4","1893583.8"]]}}"#,
                1796011200000, 60571.0, 59830.1, 59859.5,
            ),
            (
                Exchange::Coinbase,
                r#"[[1795996800,54611.84,55485.81,54817.14,54861.21,33.39]]"#,
                1795996800000, 55485.81, 54611.84, 54861.21,
            ),
            (
                Exchange::CryptoCom,
                r#"{"id":-1,"method":"public/get-candlestick","code":0,"result":{"interval":"4h","data":[{"o":"59949.05","h":"60586.25","l":"59578.15","c":"60374.53","v":"1356.2","t":1795996800000}]}}"#,
                1795996800000, 60586.25, 59578.15, 60374.53,
            ),
            (
                Exchange::Gemini,
                r#"[[1795996800000,59962.41,60544.38,59583.23,60037.99,28.58]]"#,
                1795996800000, 60544.38, 59583.23, 60037.99,
            ),
            (
                Exchange::Kraken,
                r#"{"error":[],"result":{"XXBTZUSD":[[1733788800,"97337.0","98267.9","94314.1","96655.1","96577.8","2459.1",54424]],"last":1733788800}}"#,
                1733788800000, 98267.9, 94314.1, 96655.1,
            ),
            (
                Exchange::Okx,
                r#"{"code":"0","data":[["1795996800000","54819.7","55485.1","54614.3","54758.6","11.6","643517.1","643517.1","0"]],"msg":""}"#,
                1795996800000, 55485.1, 54614.3, 54758.6,
            ),
        ];
        for (e, text, t, h, l, c) in cases {
            let got = e.parse_candles(text).unwrap_or_else(|err| panic!("{e:?}: {err}"));
            assert_eq!(got, vec![Candle { t, high: h, low: l, close: c }], "{e:?}");
        }
    }

    #[test]
    fn urls_ask_for_the_right_market_and_window() {
        let (from, to) = (1_700_000_000_000, 1_710_000_000_000);
        let u = |e: Exchange, q| e.window_url(q, Iv::D1, from, to);
        assert!(u(Exchange::Kraken, Quote::Eur).contains("pair=XBTEUR&interval=1440&since=1699999999"));
        assert!(u(Exchange::Coinbase, Quote::Usd).contains("BTC-USD/candles?granularity=86400&start=2023-11-14T22:13:20Z&end=2024-03-09T16:00:00Z"));
        assert!(u(Exchange::Binance, Quote::Eur).contains("symbol=BTCEUR&interval=1d&limit=1000&startTime=1700000000000&endTime=1710000000000"));
        assert!(u(Exchange::Bitstamp, Quote::Eur).contains("ohlc/btceur/?step=86400&limit=1000&start=1700000000&end=1710000000"));
        assert!(u(Exchange::Okx, Quote::Eur).contains("instId=BTC-EUR&bar=1Dutc&limit=100&after=1710000000001&before=1699999999999"));
        assert!(u(Exchange::CryptoCom, Quote::Usd).contains("instrument_name=BTC_USD&timeframe=1D"));
        assert!(Exchange::Gemini.window_url(Quote::Usd, Iv::H4, from, to).ends_with("btcusd/6hr"));
        assert!(Exchange::Coinbase.window_url(Quote::Eur, Iv::H4, from, to).contains("granularity=21600"));
        assert!(Exchange::Kraken.ticker_url(Quote::Usd).ends_with("pair=XBTUSD"));
    }

    #[test]
    fn windows_go_back_to_the_first_trade() {
        let now = 5000 * DAY_MS + 3_600_000;
        let first = now - 3000 * DAY_MS;
        let mut calls = Vec::new();
        // the fake exchange: one candle a day, from day 0 on
        let got = page_back(first, now, DAY_MS, 1000, &[], |from, to| {
            calls.push((from, to));
            Ok((from.div_euclid(DAY_MS)..=to.div_euclid(DAY_MS))
                .map(|d| d * DAY_MS)
                .filter(|&t| t >= from && t <= to)
                .map(|t| Candle { t, high: 1.0, low: 1.0, close: 1.0 })
                .collect())
        })
        .unwrap();
        assert_eq!(calls.len(), 4, "{calls:?}");
        assert!(calls.iter().all(|(f, t)| (t - f) / DAY_MS < 1000), "a window is one page");
        assert_eq!(got.first().unwrap().t, first.div_euclid(DAY_MS) * DAY_MS);
        assert_eq!(got.last().unwrap().t, 5000 * DAY_MS);
        assert_eq!(got.len(), 3001, "every day once");
    }

    #[test]
    fn a_market_younger_than_the_first_trade_stops_the_paging() {
        let now = 5000 * DAY_MS;
        let first = 1000 * DAY_MS;
        let listed = 4500 * DAY_MS;
        let mut n = 0;
        let got = page_back(first, now, DAY_MS, 300, &[], |from, to| {
            n += 1;
            Ok((from.max(listed) / DAY_MS..=to / DAY_MS)
                .map(|d| Candle { t: d * DAY_MS, high: 1.0, low: 1.0, close: 1.0 })
                .collect())
        })
        .unwrap();
        assert_eq!(n, 2, "stops after the window where the market starts");
        assert_eq!(got.first().unwrap().t, listed);
    }

    #[test]
    fn a_failed_later_window_keeps_the_older_days_held_now() {
        let now = 5000 * DAY_MS;
        let first = now - 3000 * DAY_MS;
        let old: Vec<Candle> = (0..=3000).map(|k| Candle { t: first + k * DAY_MS, high: 0.0, low: 0.0, close: 7.0 }).collect();
        let mut n = 0;
        let fake = |from: i64, to: i64| -> Vec<Candle> {
            (from / DAY_MS..=to / DAY_MS).map(|d| Candle { t: d * DAY_MS, high: 1.0, low: 1.0, close: 1.0 }).collect()
        };
        let got = page_back(first, now, DAY_MS, 1440, &old, |from, to| {
            n += 1;
            if n > 1 { Err("rate limit".into()) } else { Ok(fake(from, to)) }
        })
        .unwrap();
        assert_eq!(got.len(), 3001, "the whole series, not only the newest window");
        assert_eq!(got.first().unwrap().t, first);
        assert_eq!(got.last().unwrap().close, 1.0, "the new window wins where both have a day");
        // nothing held yet: an error (retried soon), not a short series stored as fine
        let mut n = 0;
        let got = page_back(first, now, DAY_MS, 1440, &[], |from, to| {
            n += 1;
            if n > 1 { Err("x".into()) } else { Ok(fake(from, to)) }
        });
        assert!(got.is_err());
    }

    #[test]
    fn a_source_with_a_short_memory_starts_the_series_later() {
        // Kraken keeps 720 days: a first trade 2000 days ago gets the newest 720
        let now = 5000 * DAY_MS;
        let first = Exchange::Kraken
            .history_limit()
            .map(|n| (now - 2000 * DAY_MS).max(now - (n as i64 - 1) * DAY_MS))
            .unwrap();
        assert_eq!((now - first) / DAY_MS, 719);
    }

    #[test]
    fn recent_pages_when_more_than_one_page_is_asked() {
        // OKX (100 a page) asked for a Week of hours: 168, not cut to 100
        const H: i64 = 3_600_000;
        let now = 500_000 * H;
        let mut calls = 0;
        let got = page_back(now - 168 * H, now, H, Exchange::Okx.page(), &[], |from, to| {
            calls += 1;
            Ok((from.div_euclid(H)..=to.div_euclid(H)).map(|h| Candle { t: h * H, high: 1.0, low: 1.0, close: 1.0 }).filter(|c| c.t >= from).collect())
        })
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(got.len(), 169, "every hour once, from the first to now");
        // 4-hour candles asked from a 6-hour source: 180 × 4 h = 120 × 6 h
        assert_eq!(Exchange::Coinbase.interval(Iv::H4), Iv::H6);
    }

    #[test]
    #[ignore = "asks every exchange over the network"]
    fn live_prices() {
        let now = chrono::Utc::now().timestamp_millis();
        for e in Exchange::ALL {
            for &q in e.quotes() {
                let t = e.ticker(q).unwrap_or_else(|err| panic!("{e:?} {q:?}: {err}"));
                let c = e.recent(q, Iv::H1, 24, now).unwrap_or_else(|err| panic!("{e:?} {q:?}: {err}"));
                let d = e.daily_since(q, now - 400 * DAY_MS, now, None).unwrap_or_else(|err| panic!("{e:?} {q:?}: {err}"));
                println!("{:<11} {} last {:>9.2} {}h candles {} days {}", e.name(), q.code(), t.last, 1, c.len(), d.len());
                assert!(c.len() >= 20, "{e:?} {q:?} hourly {}", c.len());
                assert!(d.len() >= 350, "{e:?} {q:?} daily {}", d.len());
            }
        }
    }
}
