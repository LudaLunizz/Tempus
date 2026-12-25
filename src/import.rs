// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Reading an exchange's trade history export (a CSV file) into the trade log: only the
//! BTC buys and sells in the log's currency (EUR or USD), nothing else.
//!
//! The exchange is found from the columns of the file (see [`Layout`]); the columns are
//! found by their names, so a file with its columns in another order, or opened and
//! saved again in a spreadsheet (semicolons, decimal commas), is read too. Nothing is
//! added until the user confirms the preview; a trade whose id (or, without an id, the
//! same date, side, amount and price) is already in the log is left out, so importing the
//! same file twice adds nothing.
//!
//! Each layout only says which column holds what and how a row reads; the numbers, dates,
//! time zones, fees and the check against the log are the same for all of them.

#![forbid(unsafe_code)]

use crate::exchanges::Quote;
use crate::trades::{MAX_BTC, MAX_PRICE, Side, Trade, parse_num, parse_num_comma};
use chrono::{DateTime, Local, NaiveDate, NaiveTime};

/// What an export would add, shown before anything is imported.
#[derive(Debug, Default)]
pub struct Plan {
    /// The layout the file was read as ("Kraken trades").
    pub format: &'static str,
    /// New trades (id 0: the log gives them one on import).
    pub new: Vec<Trade>,
    /// Already in the log.
    pub known: usize,
    /// Rows that are not a BTC buy or sell (deposits, other coins, staking...).
    pub other: usize,
    /// BTC buys and sells in another currency than the log's (left out).
    pub other_currency: usize,
    /// Buys and sells that did not go through (status pending, cancelled, failed).
    pub not_done: usize,
    /// Rows that could not be read: (line number, why); the first few only.
    pub bad: Vec<(usize, String)>,
    pub bad_count: usize,
    /// Fees in another coin (not the log's currency, not BTC) that were left out.
    pub fee_skipped: usize,
    /// New trades whose fee was paid in BTC (see [`BTC_FEE_NOTE`]).
    pub fee_btc: usize,
}

/// The end of the note of a trade whose fee was paid in BTC. An export does not always
/// say whether that fee came off the BTC amount or was paid on top of it; the import
/// takes the amount as traded and counts the fee in money. Marked, so a holding that
/// differs from the exchange's can be traced to these trades (and corrected by hand).
pub const BTC_FEE_NOTE: &str = "fee paid in BTC: check the amount";

// ---------------------------------------------------------------- cells

/// Split one CSV line; quotes may hold the separator and doubled quotes.
fn split(line: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                cur.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            c if c == sep && !quoted => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    out.push(cur);
    out.into_iter().map(|s| s.trim().to_owned()).collect()
}

/// "Received / Paid Amount" → "received/paidamount"
fn norm(h: &str) -> String {
    h.chars()
        // OKX's old export puts a byte order mark in front of every header cell
        .filter(|c| !c.is_whitespace() && *c != '_' && *c != '\u{feff}')
        .flat_map(char::to_lowercase)
        .collect()
}

enum Zone {
    Named(chrono_tz::Tz),
    Fixed(chrono::FixedOffset),
}

/// The export's zone: an IANA name ("Europe/Brussels") or a plain offset ("+01:00",
/// "UTC+1", "GMT-0530", "UTC", "Z").
fn export_zone(z: &str) -> Option<Zone> {
    let z = z.trim();
    if matches!(z.to_uppercase().as_str(), "UTC" | "GMT" | "Z") {
        return Some(Zone::Fixed(chrono::FixedOffset::east_opt(0)?));
    }
    if let Ok(tz) = z.parse::<chrono_tz::Tz>() {
        return Some(Zone::Named(tz));
    }
    let t = z.strip_prefix("UTC").or_else(|| z.strip_prefix("GMT")).unwrap_or(z);
    let sign = match t.chars().next()? {
        '+' => 1,
        '-' | '−' => -1,
        _ => return None,
    };
    let body: String = t.chars().skip(1).filter(|c| *c != ':').collect();
    if body.is_empty() || body.len() > 4 || !body.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (h, m) = if body.len() <= 2 { (body.as_str(), "0") } else { body.split_at(body.len() - 2) };
    let secs = h.parse::<i32>().ok()? * 3600 + m.parse::<i32>().ok()? * 60;
    chrono::FixedOffset::east_opt(sign * secs).map(Zone::Fixed)
}

/// A wall-clock time in `tz`, as this PC's local time.
fn local_of<T: chrono::TimeZone>(tz: &T, at: chrono::NaiveDateTime) -> Option<DateTime<Local>> {
    crate::eds::wall(tz, at).map(|d| d.with_timezone(&Local))
}

/// The number of a cell, without its sign and without a unit written in it ("-0.0123",
/// "0.01 BTC", "0.001BTC", "€ 520", "$1,200.00").
/// `comma`: the file's numbers have a decimal comma (a spreadsheet in a decimal-comma
/// locale, see `comma_cell`), so "1,234" is 1.234 and not 1234.
fn size(s: &str, comma: bool) -> Option<f64> {
    // "($1,234.56)": a negative written in brackets
    let t = s.trim();
    let t = t.strip_prefix('(').and_then(|t| t.strip_suffix(')')).unwrap_or(t);
    let t = strip_unit(t.trim());
    // "-€590.00" and "€-590.00" both occur
    let t = t.strip_prefix(['-', '+', '−']).unwrap_or(t);
    let t = t.strip_prefix(['$', '€']).unwrap_or(t).trim();
    let t = t.strip_prefix(['-', '+', '−']).unwrap_or(t);
    if comma { parse_num_comma(t) } else { parse_num(t) }
}

/// "0.01 BTC" → "0.01"; "0.001BTC" → "0.001"; "-0.5" stays.
fn strip_unit(t: &str) -> &str {
    let end = t.trim_end_matches(|c: char| c.is_ascii_alphabetic()).trim_end();
    // only a unit after a number ("1e5" keeps its e: the letters must not follow an 'e')
    if end.len() < t.len() && end.ends_with(|c: char| c.is_ascii_digit() || c == '.') {
        end
    } else {
        t
    }
}

/// The unit written in a number cell ("0.01 BTC" → "BTC"), upper case; "" without one.
fn unit_of(t: &str) -> String {
    let t = t.trim().trim_start_matches(['(', '-', '+', '−']);
    // "€59000.00", "$1,234.56"
    if t.starts_with('€') {
        return "EUR".into();
    }
    if t.starts_with('$') {
        return "USD".into();
    }
    let t = t.trim_end_matches(')');
    let n = strip_unit(t);
    if n.len() < t.len() { t[n.len()..].trim().to_uppercase() } else { String::new() }
}

/// A cell that shows the file writes numbers with a decimal comma.
/// - In a ';' file (a spreadsheet's) any "0,5": a digit, a comma, a digit; but not
///   "52,000.50", whose last dot comes after its last comma (a grouping comma).
/// - In a ',' file such a number must be quoted, and "1,234" could as well be a grouped
///   thousand: only a number whose comma is a decimal one for sure counts: a comma after
///   the last dot ("55.000,50"), or one comma with not three digits after it ("52000,5")
///   or after a whole part of zeros ("0,123").
fn comma_cell(cell: &str, sep: char) -> bool {
    let t = strip_unit(cell.trim());
    let b = t.as_bytes();
    let digit_comma_digit = b.windows(3).any(|w| w[0].is_ascii_digit() && w[1] == b',' && w[2].is_ascii_digit());
    if !digit_comma_digit {
        return false;
    }
    if sep == ';' {
        return t.rfind('.') < t.rfind(',');
    }
    let t = t.strip_prefix(['-', '+', '−']).unwrap_or(t);
    let t: String = t.chars().filter(|c| !c.is_whitespace() && !matches!(c, '€' | '$' | '\'' | '_')).collect();
    if !t.chars().all(|c| c.is_ascii_digit() || c == ',' || c == '.') {
        return false; // not a number
    }
    let c = t.rfind(',').expect("has a comma");
    match t.rfind('.') {
        Some(d) => c > d,
        None => {
            let (whole, frac) = (&t[..c], &t[c + 1..]);
            t.matches(',').count() == 1 && (frac.len() != 3 || whole.bytes().all(|b| b == b'0'))
        }
    }
}

/// "%y-%m-%d": Binance writes a two-digit year in some exports ("24-03-08").
const DATE_FORMATS: [&str; 9] =
    ["%Y-%m-%d", "%Y/%m/%d", "%d/%m/%Y", "%d-%m-%Y", "%d.%m.%Y", "%m/%d/%Y", "%b %d, %Y", "%d %b %Y", "%y-%m-%d"];

/// A date in one format; years before Bitcoin (a short "26" read by `%Y` as 0026) are
/// not a date of a trade.
fn read_date(d: &str, fm: &str) -> Option<NaiveDate> {
    use chrono::Datelike;
    NaiveDate::parse_from_str(d, fm).ok().filter(|x| x.year() >= 2009)
}

/// "09:05:00", "9:05:00", "09:05:00.123" (or ",123", as a spreadsheet with decimal
/// commas writes it), "09:05", "1:45:12 PM"; else no time.
fn read_time(t: &str) -> Option<NaiveTime> {
    let t = t.trim().replace(',', ".");
    let t = t.replace("a.m.", "AM").replace("p.m.", "PM");
    ["%H:%M:%S", "%H:%M:%S%.f", "%H:%M", "%I:%M:%S %p", "%I:%M:%S%.f %p", "%I:%M %p"]
        .iter()
        .find_map(|fm| NaiveTime::parse_from_str(&t, fm).ok())
}

/// A date and time in one cell: an absolute time with its offset
/// ("2026-11-20T09:30:00.000Z", "2026-11-20 09:30:00+00:00"), or a date, a time and maybe
/// a zone ("2026-11-20 09:30:00 UTC", "11/20/2026 9:30 AM", "Nov. 20, 2026, 09:30 AM").
enum Stamp {
    At(DateTime<chrono::FixedOffset>),
    Parts { date: String, time: String, zone: String },
}

fn stamp(cell: &str) -> Stamp {
    let c = cell.trim();
    if let Ok(t) = DateTime::parse_from_rfc3339(c) {
        return Stamp::At(t);
    }
    // "2026-11-20 09:30:00+00:00", "...Z" with a space for the T
    for fm in ["%Y-%m-%d %H:%M:%S%.f%:z", "%Y-%m-%d %H:%M:%S%.f%z", "%Y-%m-%dT%H:%M:%S%.f%z"] {
        if let Ok(t) = DateTime::parse_from_str(c, fm) {
            return Stamp::At(t);
        }
    }
    let mut rest = c.to_owned();
    let mut zone = String::new();
    for z in [" UTC", " GMT", "Z", " (UTC)"] {
        if let Some(r) = rest.strip_suffix(z) {
            rest = r.trim_end().to_owned();
            zone = "UTC".into();
            break;
        }
    }
    // the date ends at a 'T' between digits, or before the first part with a ':'
    if let Some(i) = rest.find('T').filter(|&i| i > 0 && rest[..i].ends_with(|c: char| c.is_ascii_digit())) {
        return Stamp::Parts { date: rest[..i].to_owned(), time: rest[i + 1..].to_owned(), zone };
    }
    let words: Vec<&str> = rest.split([' ', ',']).filter(|w| !w.is_empty()).collect();
    match words.iter().position(|w| w.contains(':')) {
        Some(k) => {
            // "Nov. 20, 2026, 09:30 AM" → "Nov 20, 2026"; "13 Apr 2021, 09:54:54" →
            // "13 Apr 2021"; the dot of a short month is dropped ("Mar." but "May")
            let w: Vec<String> = words[..k]
                .iter()
                .map(|w| {
                    let w = w.trim_end_matches('.');
                    if w.eq_ignore_ascii_case("sept") { "Sep".to_owned() } else { w.to_owned() }
                })
                .collect();
            let date = if k == 3 && w[0].starts_with(|c: char| c.is_ascii_alphabetic()) {
                format!("{} {}, {}", w[0], w[1], w[2])
            } else {
                w.join(" ")
            };
            Stamp::Parts { date, time: words[k..].join(" "), zone }
        }
        None => Stamp::Parts { date: rest, time: String::new(), zone },
    }
}

// ---------------------------------------------------------------- layouts

/// The exports that are read. The first layout whose needed columns are all in the
/// file wins, so a layout with more particular columns comes before a looser one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Layout {
    BitvavoApp,
    BitvavoApi,
    /// trades.csv of History → Export.
    KrakenTrades,
    /// Statements → Transaction history (every version since 2021).
    CoinbaseApp,
    /// Statements → Advanced Trade → Fills (the old Coinbase Pro layout).
    CoinbaseFills,
    /// Orders → Spot Order → Trade History, the layout since 2021.
    BinanceTrades,
    /// The older layout with Market, Type and Fee Coin.
    BinanceTradesOld,
    BinanceUs,
    /// Transaction history in the new "RFC 4180" form.
    BitstampNew,
    /// Transaction history in the old form ("0.1 BTC", "Mar. 15, 2020, 09:05 AM").
    BitstampOld,
    Bitpanda,
    BitpandaOld,
    /// crypto_transactions_record_*.csv of the app.
    CryptoComApp,
    /// The transaction history (xlsx) saved as CSV.
    Gemini,
    /// KuCoin's order and fill exports since 2023 (the zone is in the time column's name).
    KuCoin,
    KuCoinOld,
    /// Order centre → Trade history: two rows per fill, one per currency.
    Okx,
    Revolut,
    /// crypto_account_orders from Robinhood's data export.
    Robinhood,
    /// Date, side, amount, price (and fee): a file made by hand or by another tool.
    Generic,
}

impl Layout {
    pub const ALL: [Layout; 20] = [
        Layout::BitvavoApp,
        Layout::BitvavoApi,
        Layout::KrakenTrades,
        Layout::CoinbaseApp,
        Layout::CoinbaseFills,
        Layout::BinanceTrades,
        Layout::BinanceTradesOld,
        Layout::BinanceUs,
        Layout::BitstampNew,
        Layout::BitstampOld,
        Layout::Bitpanda,
        Layout::BitpandaOld,
        Layout::CryptoComApp,
        Layout::Gemini,
        Layout::KuCoin,
        Layout::KuCoinOld,
        Layout::Okx,
        Layout::Revolut,
        Layout::Robinhood,
        Layout::Generic,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Layout::BitvavoApp => "Bitvavo transaction history",
            Layout::BitvavoApi => "Bitvavo transaction history (API)",
            Layout::KrakenTrades => "Kraken trades export",
            Layout::CoinbaseApp => "Coinbase transaction history",
            Layout::CoinbaseFills => "Coinbase Advanced fills",
            Layout::BinanceTrades | Layout::BinanceTradesOld => "Binance spot trade history",
            Layout::BinanceUs => "Binance.US transaction history",
            Layout::BitstampNew | Layout::BitstampOld => "Bitstamp transaction history",
            Layout::Bitpanda | Layout::BitpandaOld => "Bitpanda transaction history",
            Layout::CryptoComApp => "Crypto.com app transactions",
            Layout::Gemini => "Gemini transaction history",
            Layout::KuCoin | Layout::KuCoinOld => "KuCoin spot trade history",
            Layout::Okx => "OKX trade history",
            Layout::Revolut => "Revolut crypto statement",
            Layout::Robinhood => "Robinhood crypto orders",
            Layout::Generic => "trade list",
        }
    }

    /// The exchange, for the note of an imported trade ("Kraken import").
    pub fn exchange(self) -> &'static str {
        match self {
            Layout::BitvavoApp | Layout::BitvavoApi => "Bitvavo",
            Layout::KrakenTrades => "Kraken",
            Layout::CoinbaseApp | Layout::CoinbaseFills => "Coinbase",
            Layout::BinanceTrades | Layout::BinanceTradesOld => "Binance",
            Layout::BinanceUs => "Binance.US",
            Layout::BitstampNew | Layout::BitstampOld => "Bitstamp",
            Layout::Bitpanda | Layout::BitpandaOld => "Bitpanda",
            Layout::CryptoComApp => "Crypto.com",
            Layout::Gemini => "Gemini",
            Layout::KuCoin | Layout::KuCoinOld => "KuCoin",
            Layout::Okx => "OKX",
            Layout::Revolut => "Revolut",
            Layout::Robinhood => "Robinhood",
            Layout::Generic => "CSV",
        }
    }

    /// The columns: (role, names it goes by, needed). Names are compared after [`norm`]
    /// (no spaces or underscores, lower case); a name ending in `*` is a prefix.
    fn columns(self) -> &'static [(Role, &'static [&'static str], bool)] {
        use Role::*;
        match self {
            Layout::BitvavoApp => &[
                (Kind, &["type"], true),
                (Base, &["currency"], true),
                (Amount, &["amount"], true),
                (Date, &["date"], true),
                (Time, &["time"], false),
                (ZoneCol, &["timezone"], false),
                (QuoteCur, &["quotecurrency"], false),
                (Price, &["quoteprice"], false),
                (Total, &["received/paidamount", "receivedorpaidamount"], false),
                (TotalCur, &["received/paidcurrency", "receivedorpaidcurrency"], false),
                (Fee, &["feeamount", "fee"], false),
                (FeeCur, &["feecurrency"], false),
                (Status, &["status"], false),
                (Id, &["transactionid", "id"], false),
            ],
            Layout::BitvavoApi => &[
                (Kind, &["type"], true),
                (When, &["executedat"], true),
                (SentCur, &["sentcurrency"], true),
                (Sent, &["sentamount"], true),
                (RecvCur, &["receivedcurrency"], true),
                (Recv, &["receivedamount"], true),
                (QuoteCur, &["pricecurrency"], false),
                (Price, &["priceamount"], false),
                (Fee, &["feesamount", "feeamount"], false),
                (FeeCur, &["feescurrency", "feecurrency"], false),
                (Status, &["status"], false),
                (Id, &["transactionid", "id"], false),
            ],
            Layout::KrakenTrades => &[
                (Id, &["txid"], true),
                (Extra, &["ordertxid"], true),
                (Pair, &["pair"], true),
                (When, &["time"], true),
                (Kind, &["type"], true),
                (Amount, &["vol"], true),
                (Price, &["price"], false),
                (Total, &["cost"], false),
                (Fee, &["fee"], false),
            ],
            Layout::CoinbaseApp => &[
                (When, &["timestamp"], true),
                (Kind, &["transactiontype"], true),
                (Base, &["asset"], true),
                (Amount, &["quantitytransacted"], true),
                (QuoteCur, &["pricecurrency", "spotpricecurrency"], false),
                // the oldest version names the currency in the column: "EUR Spot Price at Transaction"
                (Price, &["priceattransaction", "spotpriceattransaction", "*spotpriceattransaction"], false),
                (Total, &["subtotal", "*subtotal"], false),
                (Fee, &["feesand/orspread", "fees", "*fees"], false),
                (Notes, &["notes"], false),
                (Id, &["id"], false),
            ],
            Layout::CoinbaseFills => &[
                (Id, &["tradeid"], true),
                (Pair, &["product"], true),
                (Kind, &["side"], true),
                (When, &["createdat"], true),
                (Amount, &["size"], true),
                (Base, &["sizeunit"], false),
                (Price, &["price"], false),
                (Fee, &["fee"], false),
                (FeeCur, &["price/fee/totalunit"], false),
            ],
            Layout::BinanceTrades => &[
                // not plain "date": a hand-made "Date,Pair,Side,Quantity" list was read as
                // Binance's, its times as UTC
                (When, &["date(utc)"], true),
                (Pair, &["pair"], true),
                (Kind, &["side"], true),
                (Amount, &["executed", "quantity"], true),
                (Price, &["price"], false),
                // the quote currency paid or received ("30.00000000EUR")
                (Total, &["amount"], false),
                (Fee, &["fee"], false),
            ],
            Layout::BinanceTradesOld => &[
                (When, &["date(utc)", "date"], true),
                (Pair, &["market"], true),
                (Kind, &["type"], true),
                (Amount, &["amount"], true),
                (Total, &["total"], true),
                (FeeCur, &["feecoin"], true),
                (Price, &["price"], false),
                (Fee, &["fee"], false),
            ],
            Layout::BinanceUs => &[
                (When, &["time"], true),
                (Category, &["category"], true),
                (Kind, &["operation"], true),
                (Base, &["baseasset"], true),
                (Amount, &["realizedamountforbaseasset"], true),
                (QuoteCur, &["quoteasset"], true),
                (Total, &["realizedamountforquoteasset"], false),
                (Extra, &["realizedamountforquoteassetinusd", "realizedamountforquoteassetinusdvalue"], false),
                (FeeCur, &["feeasset"], false),
                (Fee, &["realizedamountforfeeasset"], false),
                (Id, &["transactionid"], false),
            ],
            Layout::BitstampNew => &[
                (Category, &["type"], true),
                (Kind, &["subtype"], true),
                (When, &["datetime"], true),
                (Amount, &["amount"], true),
                (Base, &["amountcurrency"], true),
                (Total, &["value"], false),
                (QuoteCur, &["valuecurrency"], false),
                (Price, &["rate"], false),
                (Fee, &["fee"], false),
                (FeeCur, &["feecurrency"], false),
                (Id, &["id"], false),
            ],
            Layout::BitstampOld => &[
                (Category, &["type"], true),
                (Kind, &["subtype"], true),
                (When, &["datetime"], true),
                (Amount, &["amount"], true),
                (Total, &["value"], true),
                (Price, &["rate"], false),
                (Fee, &["fee"], false),
            ],
            Layout::Bitpanda => &[
                (Id, &["transactionid"], true),
                (When, &["timestamp"], true),
                (Kind, &["transactiontype"], true),
                (Amount, &["amountasset"], true),
                (Base, &["asset"], true),
                (Total, &["amountfiat"], false),
                (QuoteCur, &["fiat"], false),
                (Price, &["assetmarketprice"], false),
                (Extra, &["assetmarketpricecurrency"], false),
                (Category, &["assetclass"], false),
                (Fee, &["fee"], false),
                (FeeCur, &["feeasset"], false),
            ],
            Layout::BitpandaOld => &[
                (Id, &["id"], true),
                (Kind, &["type"], true),
                (Extra, &["in/out"], true),
                (Total, &["amountfiat"], true),
                (QuoteCur, &["fiat"], true),
                (Amount, &["amountasset"], true),
                (Base, &["asset"], true),
                (When, &["createdat"], true),
                (Status, &["status"], false),
            ],
            Layout::CryptoComApp => &[
                (When, &["timestamp(utc)"], true),
                (Kind, &["transactionkind"], true),
                (Base, &["currency"], true),
                (Amount, &["amount"], true),
                (RecvCur, &["tocurrency"], false),
                (Recv, &["toamount"], false),
                (TotalCur, &["nativecurrency"], false),
                (Total, &["nativeamount"], false),
                (Id, &["transactionhash"], false),
            ],
            Layout::Gemini => &[
                (Date, &["date"], true),
                (Time, &["time(utc)"], true),
                (Kind, &["type"], true),
                (Pair, &["symbol"], true),
                (Amount, &["btcamountbtc"], true),
                (Total, &["usdamountusd", "euramounteur"], false),
                (Fee, &["fee(usd)usd", "fee(eur)eur"], false),
                (Id, &["tradeid"], false),
            ],
            Layout::KuCoin => &[
                (When, &["filledtime*"], true),
                (Pair, &["symbol"], true),
                (Kind, &["side"], true),
                (Amount, &["filledamount"], true),
                (Price, &["avg.filledprice"], false),
                (Total, &["filledvolume"], false),
                (Fee, &["fee"], false),
                (FeeCur, &["feecurrency"], false),
                (Status, &["status"], false),
                // no Id: the fill export has the order's id on each fill of it, as KuCoinOld
            ],
            Layout::KuCoinOld => &[
                (When, &["tradecreatedat"], true),
                (Pair, &["symbol"], true),
                (Kind, &["side"], true),
                (Amount, &["size"], true),
                (Price, &["price"], false),
                (Total, &["funds"], false),
                (Fee, &["fee"], false),
                (FeeCur, &["feecurrency"], false),
                // no Id: its orderId is the same on every fill of an order, so the second
                // fill was taken as "already in the log"
            ],
            Layout::Okx => &[
                (Id, &["id"], true),
                (When, &["time"], true),
                (Category, &["tradetype"], true),
                (Pair, &["symbol"], true),
                (Kind, &["action"], true),
                (Amount, &["amount"], true),
                (Price, &["filledprice"], true),
                (Extra, &["balanceunit"], true),
                (Fee, &["fee"], false),
                (FeeCur, &["feeunit"], false),
            ],
            Layout::Revolut => &[
                (Base, &["symbol"], true),
                (Kind, &["type"], true),
                (Amount, &["quantity"], true),
                (Price, &["price"], true),
                (Total, &["value"], true),
                (When, &["date"], true),
                (Fee, &["fees"], false),
            ],
            Layout::Robinhood => &[
                (Id, &["uuid"], true),
                (When, &["timeentered"], true),
                (Base, &["symbol"], true),
                (Kind, &["side"], true),
                (Amount, &["quantity"], true),
                (Status, &["state"], true),
                (Price, &["averageprice"], false),
                (Total, &["notional"], false),
            ],
            Layout::Generic => &[
                (Kind, &["side", "type", "buy/sell", "action"], true),
                (When, &["date", "datetime", "time", "timestamp", "dateutc", "date(utc)"], true),
                (Amount, &["amount", "quantity", "btc", "amountbtc", "size", "volume"], true),
                (Price, &["price", "priceperbtc", "rate"], false),
                (Total, &["total", "cost", "value"], false),
                (Fee, &["fee", "fees"], false),
                (FeeCur, &["feecurrency", "feecoin"], false),
                (Base, &["coin", "asset", "base", "currency"], false),
                (QuoteCur, &["quotecurrency", "quote", "fiat"], false),
                (Pair, &["pair", "market", "symbol"], false),
                (Status, &["status"], false),
                // after When: "Date,Time" gives the time here, "Time" alone is the When
                (Time, &["time"], false),
                // no Id: a list's own 1, 2, 3 matched another exchange's trade ids
            ],
        }
    }

    /// The zone of a time without one in the file: most exchanges write UTC; Bitvavo's
    /// app export names its zone in a column, Revolut writes local time, old KuCoin
    /// exports Singapore time; a file of unknown origin is taken as written on this PC.
    fn default_zone(self) -> &'static str {
        match self {
            Layout::Generic | Layout::BitvavoApp | Layout::Revolut => "",
            Layout::KuCoinOld => "+08:00",
            _ => "UTC",
        }
    }

    /// Reads one row; `None` when it is no BTC buy or sell at all (a deposit, a reward,
    /// the other leg of a fill).
    fn read(self, c: &Cells) -> Option<Row> {
        let mut r = Row { amount: c.get(Role::Amount), ..Row::default() };
        r.price = c.get(Role::Price);
        r.total = c.get(Role::Total);
        r.fee = c.get(Role::Fee);
        r.fee_cur = c.up(Role::FeeCur);
        r.when = c.get(Role::When);
        r.status = c.low(Role::Status);
        r.id = c.get(Role::Id);
        r.base = c.up(Role::Base);
        r.quote = c.up(Role::QuoteCur);
        if let Some((b, q)) = pair(&c.get(Role::Pair)) {
            r.base = b;
            r.quote = q;
        }
        match self {
            Layout::BitvavoApp => {
                r.side = side_of(&c.get(Role::Kind))?;
                r.total_cur = c.up(Role::TotalCur);
                r.when = c.get(Role::Date);
                r.time = c.get(Role::Time);
                r.zone = c.get(Role::ZoneCol);
            }
            Layout::BitvavoApi => {
                r.side = side_of(&c.get(Role::Kind))?;
                let (b, q, ba, qa) = match r.side {
                    Side::Buy => (Role::RecvCur, Role::SentCur, Role::Recv, Role::Sent),
                    Side::Sell => (Role::SentCur, Role::RecvCur, Role::Sent, Role::Recv),
                };
                r.base = c.up(b);
                r.quote = c.up(q);
                r.amount = c.get(ba);
                r.total = c.get(qa);
                r.total_cur = r.quote.clone();
                // the price currency is the quote's; a price in another one is not used
                if c.up(Role::QuoteCur) != r.quote {
                    r.price.clear();
                }
            }
            Layout::KrakenTrades => {
                r.side = side_of(&c.get(Role::Kind))?;
                // the fee is always in the quote currency
                r.fee_cur = r.quote.clone();
            }
            Layout::CoinbaseApp => {
                r.side = side_of(&c.get(Role::Kind))?;
                // the oldest version: the currency is in the price column's name
                if r.quote.is_empty() {
                    r.quote = c.name(Role::Price).get(..3).unwrap_or("").to_uppercase();
                }
                // an Advanced Trade row: its own market and fill price are only in the
                // note ("Bought 0.0001 BTC for 4.50 EUR on BTC-EUR at 45000.00 EUR/BTC"); the
                // price column holds the spot price in the account's currency
                let notes = c.get(Role::Notes);
                if let Some((q, price)) = coinbase_fill(&notes) {
                    if q != r.quote {
                        // the subtotal and fee are in the account's currency, not the market's
                        r.total.clear();
                        r.fee_cur = r.quote.clone();
                    }
                    r.quote = q;
                    r.price = price;
                }
                if r.fee_cur.is_empty() {
                    r.fee_cur = r.quote.clone();
                }
            }
            Layout::CoinbaseFills | Layout::KuCoinOld | Layout::KuCoin => {
                r.side = side_of(&c.get(Role::Kind))?;
                // a cancelled order that filled in part did buy or sell that part; one that
                // filled nothing is left out by its zero amount
                if self == Layout::KuCoin && ["cancel", "canceled", "cancelled"].contains(&r.status.as_str()) {
                    r.status.clear();
                }
                // KuCoin's order export: "deal" and "part_deal" are done
                if r.status.contains("deal") {
                    r.status.clear();
                }
            }
            Layout::BinanceTrades | Layout::BinanceTradesOld => {
                r.side = side_of(&c.get(Role::Kind))?;
            }
            Layout::BinanceUs => {
                if !c.low(Role::Category).contains("spot") {
                    return None;
                }
                r.side = side_of(&c.get(Role::Kind))?;
                // the quote amount is sometimes only in its USD column
                if r.total.is_empty() && r.quote == "USD" {
                    r.total = c.get(Role::Extra);
                }
                r.total_cur = r.quote.clone();
            }
            Layout::BitstampNew | Layout::BitstampOld => {
                if c.low(Role::Category) != "market" {
                    return None;
                }
                r.side = side_of(&c.get(Role::Kind))?;
                if self == Layout::BitstampOld {
                    // "0.10000000 BTC", "1500.00 EUR": the units are in the cells
                    r.base = unit_of(&r.amount);
                    r.quote = unit_of(&r.total);
                }
                r.total_cur = r.quote.clone();
            }
            Layout::Bitpanda | Layout::BitpandaOld => {
                // the same file holds stocks, ETFs and metals
                let class = c.low(Role::Category);
                if !class.is_empty() && class != "cryptocurrency" {
                    return None;
                }
                r.side = side_of(&c.get(Role::Kind))?;
                if self == Layout::Bitpanda {
                    let pc = c.up(Role::Extra);
                    if !pc.is_empty() && pc != r.quote {
                        r.price.clear();
                    }
                } else if !r.status.is_empty() && r.status != "finished" {
                    r.not_done = true;
                }
                r.total_cur = r.quote.clone();
            }
            Layout::CryptoComApp => {
                let kind = c.low(Role::Kind);
                match kind.as_str() {
                    // bought with a card: the coin's row, its worth in the native currency
                    "crypto_purchase" => {
                        r.side = Side::Buy;
                        r.quote = c.up(Role::TotalCur);
                    }
                    "viban_purchase" | "van_purchase" | "recurring_buy_order"
                    | "trading.limit_order.cash_account.purchase_commit" => {
                        r.side = Side::Buy;
                        r.quote = r.base.clone();
                        r.total = r.amount.clone();
                        r.base = c.up(Role::RecvCur);
                        r.amount = c.get(Role::Recv);
                    }
                    "crypto_viban_exchange" | "crypto_to_van_sell_order" | "trading.limit_order.fiat_wallet.sell_commit" => {
                        r.side = Side::Sell;
                        r.quote = c.up(Role::RecvCur);
                        r.total = c.get(Role::Recv);
                    }
                    _ => return None,
                }
                r.total_cur = r.quote.clone();
            }
            Layout::Gemini => {
                r.side = side_of(&c.get(Role::Kind))?;
                // every currency of the account has its own columns: the row's pair picks
                // them (a file with USD and EUR columns read a BTCEUR row's empty USD cell)
                let q = r.quote.to_lowercase();
                if let Some(t) = c.named(&format!("{q}amount{q}")) {
                    r.total = t;
                    r.fee = c.named(&format!("fee({q}){q}")).unwrap_or_default();
                } else if c.name(Role::Total).starts_with("eur") {
                    r.quote = "EUR".into();
                }
                r.total_cur = r.quote.clone();
                r.fee_cur = r.quote.clone();
                r.when = c.get(Role::Date);
                r.time = c.get(Role::Time);
                // summary rows at the end have no date
                if r.when.is_empty() {
                    return None;
                }
            }
            Layout::Okx => {
                if !c.low(Role::Category).contains("spot") {
                    return None;
                }
                // two rows per fill: the coin's leg says what was bought or sold; the
                // money leg of the same fill is left out
                if !is_btc(&c.up(Role::Extra)) {
                    return None;
                }
                r.side = side_of(&c.get(Role::Kind))?;
                // a fee in BTC on a buy came off the BTC received
                r.fee_in_amount = true;
            }
            Layout::Revolut => {
                r.side = side_of(&c.get(Role::Kind))?;
            }
            Layout::Robinhood => {
                r.side = side_of(&c.get(Role::Kind))?;
                if r.status != "filled" {
                    r.not_done = true;
                }
                r.status.clear();
                r.quote = "USD".into();
                r.total_cur = r.quote.clone();
            }
            Layout::Generic => {
                r.side = side_of(&c.get(Role::Kind))?;
                r.time = c.get(Role::Time);
                // a file of one coin and one currency may leave both out
                if r.base.is_empty() {
                    r.base = unit_of(&r.amount);
                }
                if r.base.is_empty() {
                    r.base = "BTC".into();
                }
            }
        }
        Some(r)
    }
}

/// "Buy", "BUY", "bought", "Advanced Trade Buy", "Advance Trade Sell", "Sell - Revolut X".
fn side_of(s: &str) -> Option<Side> {
    let t = s.trim().to_lowercase();
    let first = t.split([' ', '-']).find(|w| !w.is_empty()).unwrap_or("");
    let last = t.rsplit([' ', '-']).find(|w| !w.is_empty()).unwrap_or("");
    for w in [first, last] {
        match w {
            "buy" | "bought" | "b" => return Some(Side::Buy),
            "sell" | "sold" | "s" => return Some(Side::Sell),
            _ => {}
        }
    }
    None
}

/// The market and fill price in the note of a Coinbase Advanced Trade row:
/// "... on BTC-EUR at 45000.00 EUR/BTC" → ("EUR", "45000.00").
fn coinbase_fill(notes: &str) -> Option<(String, String)> {
    let (_, rest) = notes.split_once(" on BTC-")?;
    let q: String = rest.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    let (_, at) = rest.split_once(" at ")?;
    let price = at.split_whitespace().next()?.to_owned();
    (!q.is_empty()).then(|| (q.to_uppercase(), price))
}

/// What a column holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
enum Role {
    /// Buy or sell (or the kind of row).
    Kind,
    /// A wider kind: Bitstamp's "Market", KuCoin's and OKX's trade type, Bitpanda's
    /// asset class.
    Category,
    /// The coin ("BTC").
    Base,
    /// The currency it was traded against.
    QuoteCur,
    /// "BTC-EUR", "XBTEUR", "BTC/USD".
    Pair,
    Amount,
    /// Per BTC.
    Price,
    /// The money paid or received.
    Total,
    TotalCur,
    Sent,
    SentCur,
    Recv,
    RecvCur,
    Fee,
    FeeCur,
    /// Date and time in one cell.
    When,
    Date,
    Time,
    ZoneCol,
    Status,
    Id,
    Notes,
    /// A column a layout needs for itself (an order id that tells the file apart, the
    /// unit of a fill's leg).
    Extra,
}

/// The number columns: whether the file has decimal commas is decided over these only.
const NUMBER_ROLES: [Role; 6] = [Role::Amount, Role::Price, Role::Total, Role::Sent, Role::Recv, Role::Fee];

/// The columns of a layout found in the header.
struct Bound {
    layout: Layout,
    at: std::collections::HashMap<Role, usize>,
    names: Vec<String>,
    /// The zone in the time column's name ("Filled Time(UTC+08:00)" → "UTC+08:00").
    zone: String,
}

fn bind(layout: Layout, names: &[String]) -> Option<Bound> {
    let mut at = std::collections::HashMap::new();
    for (role, aliases, needed) in layout.columns() {
        // the first alias that is a column (aliases are in order of preference), and
        // not a column another role took
        let hit = aliases.iter().find_map(|a| {
            names.iter().enumerate().position(|(i, n)| {
                let m = match (a.strip_prefix('*'), a.strip_suffix('*')) {
                    (Some(end), _) => n.ends_with(end) && n.len() > end.len(),
                    (_, Some(start)) => n.starts_with(start),
                    _ => n == a,
                };
                m && !at.values().any(|v| *v == i)
            })
        });
        match hit {
            Some(i) => {
                at.insert(*role, i);
            }
            None if *needed => return None,
            None => {}
        }
    }
    let zone = at
        .get(&Role::When)
        .and_then(|&i| names[i].split_once('('))
        .map(|(_, z)| z.trim_end_matches(')').to_uppercase())
        .filter(|z| z.starts_with("UTC") || z.starts_with("GMT"))
        .unwrap_or_default();
    Some(Bound { layout, at, names: names.to_vec(), zone })
}

/// One row's cells, looked up by role.
struct Cells<'a> {
    b: &'a Bound,
    f: &'a [String],
}

impl Cells<'_> {
    fn get(&self, r: Role) -> String {
        let v = self.b.at.get(&r).and_then(|&i| self.f.get(i)).map_or("", |s| s.trim());
        // Bitpanda writes "-" for an empty cell
        if v == "-" { String::new() } else { v.to_owned() }
    }
    fn up(&self, r: Role) -> String {
        self.get(r).to_uppercase()
    }
    fn low(&self, r: Role) -> String {
        self.get(r).to_lowercase()
    }
    /// The cell of the column with this (normalised) name.
    fn named(&self, n: &str) -> Option<String> {
        let i = self.b.names.iter().position(|x| x == n)?;
        Some(self.f.get(i).map_or("", |s| s.trim()).to_owned())
    }
    /// The (normalised) name of the role's column.
    fn name(&self, r: Role) -> &str {
        self.b.at.get(&r).and_then(|&i| self.b.names.get(i)).map_or("", |s| s.as_str())
    }
}

/// A row as its layout reads it: the numbers and dates still as text.
#[derive(Default, Debug)]
struct Row {
    side: Side,
    /// The coin, upper case ("BTC", "XBT").
    base: String,
    /// The currency it was traded in, upper case; empty when the file does not say.
    quote: String,
    amount: String,
    /// Per BTC; empty when the file only has the total.
    price: String,
    /// The money paid or received, without the fee as far as the file says.
    total: String,
    total_cur: String,
    fee: String,
    fee_cur: String,
    /// The date, or date and time, as written.
    when: String,
    /// The time, when it has a column of its own.
    time: String,
    /// The zone, when it has a column of its own.
    zone: String,
    status: String,
    /// The layout knows the row did not go through (a cancelled order).
    not_done: bool,
    /// A BTC fee on a buy came off the amount in the file (OKX): the amount held is less.
    fee_in_amount: bool,
    id: String,
}

/// "BTC-EUR", "BTC/EUR", "BTC_EUR", "BTCEUR", "XBTEUR", "XXBTZEUR" → ("BTC", "EUR").
fn pair(p: &str) -> Option<(String, String)> {
    let t: String = p.trim().to_uppercase().chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    for base in ["XXBT", "XBT", "BTC"] {
        if let Some(rest) = t.strip_prefix(base) {
            let quote = if rest.len() == 4 && rest.starts_with('Z') { &rest[1..] } else { rest };
            if !quote.is_empty() {
                return Some(("BTC".into(), quote.to_owned()));
            }
        }
    }
    // another coin: kept as is, so the row counts as "other"
    (!t.is_empty()).then(|| (t.clone(), String::new()))
}

fn is_btc(c: &str) -> bool {
    matches!(c, "BTC" | "XBT" | "XXBT")
}

/// "Binance, Bitstamp, ..., or a generic list": the exchanges whose export is read.
pub fn known_exchanges() -> String {
    let mut names: Vec<&str> = Layout::ALL.iter().map(|l| l.exchange()).filter(|e| *e != "CSV").collect();
    names.sort_unstable();
    names.dedup();
    format!("{} or a list with date, side, amount and price columns", names.join(", "))
}

// ---------------------------------------------------------------- the plan

fn sep_of(l: &str) -> char {
    if l.matches(';').count() > l.matches(',').count() { ';' } else { ',' }
}

pub fn plan(text: &str, existing: &[Trade], q: Quote) -> Result<Plan, String> {
    let text = text.trim_start_matches('\u{feff}');
    // a quoted cell may hold a line break ("line one\nline two"): its row goes on
    let mut joined: Vec<(usize, String)> = Vec::new();
    let mut open = false;
    for (i, l) in text.lines().enumerate() {
        match joined.last_mut() {
            Some((_, row)) if open => {
                row.push('\n');
                row.push_str(l);
            }
            _ => joined.push((i, l.to_owned())),
        }
        // an odd number of quotes flips it ("" inside a cell is two)
        open ^= l.matches('"').count() % 2 == 1;
    }
    // blank lines, and rows of only separators (";;;;;;" at the end of a file a
    // spreadsheet saved): those would count as "other" rows
    let lines: Vec<(usize, String)> = joined
        .into_iter()
        .filter(|(_, l)| l.chars().any(|c| !c.is_whitespace() && !matches!(c, ';' | ',' | '"')))
        .collect();
    if lines.is_empty() {
        return Err("The file is empty".into());
    }
    // the header may come after a few lines of text (a title, the account): the first
    // line of the first ten that a layout knows
    let found = lines.iter().take(10).enumerate().find_map(|(k, (_, l))| {
        let sep = sep_of(l);
        let names: Vec<String> = split(l, sep).iter().map(|h| norm(h)).collect();
        Layout::ALL.iter().find_map(|&lay| bind(lay, &names)).map(|b| (k, sep, b))
    });
    let Some((head_at, sep, b)) = found else {
        let l = &lines[0].1;
        let sep = sep_of(l);
        return Err(format!(
            "This file is not an export the import knows. Columns found: {}",
            split(l, sep).join(", ")
        ));
    };
    let rows: Vec<(usize, Vec<String>)> = lines[head_at + 1..].iter().map(|(i, l)| (*i, split(l, sep))).collect();
    let layout = b.layout;

    // whether the numbers have a decimal comma is decided once for the file (cell by
    // cell "1,234" or "1.500" would be guessed wrong): see `comma_cell`. Else the dot is
    // the decimal point, also for "1.500".
    // Only the number columns count: in a semicolon file an address, ID or a time like
    // "10:16:01,123" would switch the whole file to decimal commas ("1.500" → 1500).
    let num_cols: Vec<usize> = NUMBER_ROLES.iter().filter_map(|r| b.at.get(r).copied()).collect();
    let comma = rows
        .iter()
        .any(|(_, f)| num_cols.iter().any(|&i| f.get(i).is_some_and(|c| comma_cell(c, sep))));
    let size = |s: &str| size(s, comma);

    // OKX: a fill is two rows and only the coin's is read; the fee of a sell is on the
    // money leg (in the currency received), so it is taken from there. Both legs of a
    // fill share order id, time and price; fills that share all three (one order, one
    // second, one price level) take the money legs' fees in file order, so the total is right
    let order_col = (layout == Layout::Okx).then(|| b.names.iter().position(|n| n == "orderid")).flatten();
    let fill_key = |c: &Cells, oc: usize| Some((c.f.get(oc)?.clone(), c.get(Role::When), c.get(Role::Price)));
    let mut money_fees: std::collections::HashMap<(String, String, String), std::collections::VecDeque<(String, String)>> =
        std::collections::HashMap::new();
    if let Some(oc) = order_col {
        for (_, f) in &rows {
            let c = Cells { b: &b, f };
            if !is_btc(&c.up(Role::Extra)) && size(&c.get(Role::Fee)).is_some_and(|x| x != 0.0)
                && let Some(k) = fill_key(&c, oc)
            {
                money_fees.entry(k).or_default().push_back((c.get(Role::Fee), c.up(Role::FeeCur)));
            }
        }
    }
    let read: Vec<(usize, Row)> = rows
        .iter()
        .filter_map(|(i, f)| {
            let c = Cells { b: &b, f };
            let mut r = layout.read(&c)?;
            if size(&r.fee).is_none_or(|x| x == 0.0)
                && let Some((fee, cur)) = order_col.and_then(|oc| money_fees.get_mut(&fill_key(&c, oc)?)?.pop_front())
            {
                (r.fee, r.fee_cur) = (fee, cur);
            }
            Some((*i, r))
        })
        .collect();
    let other_rows = rows.len() - read.len();
    // one date format for the whole file: picked row by row, "11/05/2026" would be read
    // day-first while "11/25/2026" falls through to month-first in the same US file
    let date_cells: Vec<String> = read
        .iter()
        .filter_map(|(_, r)| match stamp(&r.when) {
            Stamp::Parts { date, .. } if !date.trim().is_empty() => Some(date.trim().to_owned()),
            _ => None,
        })
        .collect();
    let date_fmt = {
        // the format that reads the most cells; on a tie the earlier one in the list
        let mut best: Option<(&str, usize)> = None;
        for fm in DATE_FORMATS {
            let n = date_cells.iter().filter(|d| read_date(d, fm).is_some()).count();
            if n > 0 && best.is_none_or(|(_, b)| n > b) {
                best = Some((fm, n));
            }
        }
        best.map(|(fm, _)| fm)
    };
    let mut p = Plan { format: layout.name(), other: other_rows, ..Plan::default() };
    let mut seen_ids = std::collections::HashSet::new();
    let mut used = vec![false; existing.len()];
    // the log looked up by id, and by day and side (amount and price match within a
    // margin, see `same`): not a scan of the whole log for every row
    let known_ids: std::collections::HashSet<&str> =
        existing.iter().map(|t| t.ext_id.as_str()).filter(|id| !id.is_empty()).collect();
    let mut by_day: std::collections::HashMap<(NaiveDate, bool), Vec<usize>> = std::collections::HashMap::new();
    for (k, t) in existing.iter().enumerate() {
        by_day.entry((t.date, t.side == Side::Buy)).or_default().push(k);
    }
    let src = layout.exchange();
    for (i, r) in read {
        // a fill of nothing (a cancelled order in an order export) did not go through either
        let zero = size(&r.amount).is_some_and(|a| a == 0.0);
        if r.not_done
            || zero
            || ["pending", "open", "canceled", "cancelled", "failed", "rejected", "expired"]
                .iter()
                .any(|s| r.status.starts_with(s))
        {
            p.not_done += 1;
            continue;
        }
        if !is_btc(&r.base) {
            p.other += 1;
            continue;
        }
        // the currency: the quote column, else the unit of the total or the price
        // ("520.00 EUR"); a file that says nothing is taken as in the log's currency
        let named = [r.quote.as_str(), r.total_cur.as_str()]
            .into_iter()
            .map(str::to_owned)
            .chain([unit_of(&r.total), unit_of(&r.price)])
            .find(|c| !c.is_empty());
        if let Some(c) = &named {
            match Quote::from_code(c) {
                Some(cq) if cq == q => {}
                Some(_) => {
                    p.other_currency += 1;
                    continue;
                }
                // a trade against another coin or a stable coin (BTC-USDT)
                None => {
                    p.other += 1;
                    continue;
                }
            }
        }
        // `no_fee`: read the row again leaving out a fee paid in another coin
        let trade = |no_fee: bool| -> Result<Trade, String> {
            let mut amount = size(&r.amount).filter(|a| *a > 0.0).ok_or("no amount")?;
            // Assumed (no real export of every exchange seen): the total is the money
            // worth of the BTC, without the fee, which has its own columns. If it held the
            // fee as well, a fallback price would count that fee twice (once in the
            // price, once as fee). Only used when the price is missing.
            let price = size(&r.price)
                .filter(|x| *x > 0.0)
                .or_else(|| {
                    let cur_ok = r.total_cur.is_empty() || Quote::from_code(&r.total_cur) == Some(q);
                    cur_ok.then(|| size(&r.total)).flatten().map(|m| m / amount)
                })
                .filter(|x| *x > 0.0)
                .ok_or("no price")?;
            let (date, time) = when(&r, date_fmt, &b.zone, layout.default_zone())?;
            // an empty fee cell is no fee; one that is there but unreadable ("n/a") makes
            // the row a bad one, not a free trade
            let fee_cell = r.fee.trim();
            let fee_raw = if no_fee || fee_cell.is_empty() {
                0.0
            } else {
                size(fee_cell).ok_or_else(|| format!("fee not readable: {fee_cell:?}"))?
            };
            let fee_cur = if r.fee_cur.is_empty() { unit_of(fee_cell) } else { r.fee_cur.clone() };
            // Assumed: a BTC fee is paid on top of the BTC amount (the amount is what was
            // traded), so its money worth is a cost like a fee in money. Such trades carry
            // `BTC_FEE_NOTE`.
            let mut btc_fee = is_btc(&fee_cur) && fee_raw > 0.0;
            // where the export says the BTC fee came off the coins bought, the amount held
            // is the rest; the fee is a cost all the same, and nothing needs checking
            if btc_fee && r.fee_in_amount && r.side == Side::Buy && fee_raw < amount {
                amount -= fee_raw;
                btc_fee = false;
            }
            let fee = if fee_cur.is_empty() || Quote::from_code(&fee_cur) == Some(q) {
                fee_raw
            } else if is_btc(&fee_cur) {
                fee_raw * price
            } else {
                // e.g. paid with a discount token: not in money, left out
                if fee_raw > 0.0 && !no_fee {
                    return Err(format!("FEE:{fee_cur}"));
                }
                0.0
            };
            // the same limits as a typed trade: an overflow (a BTC fee of 1e305, a price
            // from a tiny amount) is saved as null and the whole log then fails to load
            if !(amount.is_finite() && price.is_finite() && fee.is_finite())
                || amount > MAX_BTC
                || price > MAX_PRICE
                || fee < 0.0
                // else the trade could never be saved again from the Edit form
                || fee > amount * price
            {
                return Err("amount, price or fee out of range".into());
            }
            // a zoned time stamp skips `read_date`'s year check; a future day would count
            // in the totals but never show in the history
            if date < NaiveDate::from_ymd_opt(2009, 1, 3).unwrap_or(NaiveDate::MIN)
                || date > chrono::Local::now().date_naive() + chrono::Days::new(1)
            {
                return Err(format!("date {date} out of range"));
            }
            Ok(Trade {
                id: 0,
                date,
                time,
                side: r.side,
                amount,
                price,
                fee,
                note: if btc_fee { format!("{src} import · {BTC_FEE_NOTE}") } else { format!("{src} import") },
                ext_id: r.id.clone(),
            })
        };
        let got = match trade(false) {
            Err(e) if e.starts_with("FEE:") => trade(true).map(|mut t| {
                p.fee_skipped += 1;
                t.note = format!("{src} import · fee paid in {}", &e[4..]);
                t
            }),
            got => got,
        };
        let trade = match got {
            Ok(t) => t,
            Err(e) => {
                p.bad_count += 1;
                if p.bad.len() < 5 {
                    p.bad.push((i + 1, e));
                }
                continue;
            }
        };
        // a trade already in the log stands for one row only; two equal rows in one file
        // are two trades. A row with an id matches a trade without one (typed by hand,
        // or from a file without ids); a row without an id matches any trade, also one
        // an earlier import with ids brought in.
        let any_id = trade.ext_id.is_empty();
        let mut take_typed = || {
            let hit = by_day.get(&(trade.date, trade.side == Side::Buy)).and_then(|ks| {
                ks.iter().copied().find(|&k| {
                    let t = &existing[k];
                    !used[k] && (any_id || t.ext_id.is_empty()) && same(t, &trade)
                })
            });
            if let Some(k) = hit {
                used[k] = true;
            }
            hit.is_some()
        };
        let dup = if trade.ext_id.is_empty() {
            take_typed()
        } else {
            !seen_ids.insert(trade.ext_id.clone()) || known_ids.contains(trade.ext_id.as_str()) || take_typed()
        };
        if dup {
            p.known += 1;
        } else {
            if trade.note.ends_with(BTC_FEE_NOTE) {
                p.fee_btc += 1;
            }
            p.new.push(trade);
        }
    }
    // oldest first, so the ids the log hands out follow the clock: they order trades
    // with the same time. An export that lists the newest first is turned around
    // before, so that trades in the same second keep their real order too.
    let keys: Vec<_> = p.new.iter().map(|t| t.key()).collect();
    let down = keys.windows(2).filter(|w| w[0] > w[1]).count();
    let up = keys.windows(2).filter(|w| w[0] < w[1]).count();
    if down > up {
        p.new.reverse();
    }
    p.new.sort_by_key(|t| t.key());
    Ok(p)
}

/// The local date and time of a row ("HH:MM:SS", or "" without a time).
fn when(r: &Row, date_fmt: Option<&str>, head_zone: &str, default_zone: &str) -> Result<(NaiveDate, String), String> {
    let (date, time, zone) = match stamp(&r.when) {
        Stamp::At(t) => {
            let t = t.with_timezone(&Local);
            return Ok((t.date_naive(), t.format("%H:%M:%S").to_string()));
        }
        Stamp::Parts { date, time, zone } => (date, time, zone),
    };
    let date = date.trim();
    // the file's format; a cell it does not fit (an export whose format changed over the
    // years) only when every format that reads it gives the same day, so "05/11/2026"
    // is never guessed
    let d = date_fmt
        .and_then(|fm| read_date(date, fm))
        .or_else(|| {
            let mut days = DATE_FORMATS.iter().filter_map(|fm| read_date(date, fm));
            let first = days.next()?;
            days.all(|x| x == first).then_some(first)
        })
        .ok_or_else(|| format!("date {:?} not readable", r.when))?;
    let time = if r.time.is_empty() { time } else { r.time.clone() };
    let tm = read_time(&time);
    // the export's own time zone (it need not be this PC's): to local time, so a trade
    // at 23:30 UTC lands on the right local day
    let zone = [r.zone.as_str(), zone.as_str(), head_zone, default_zone].into_iter().find(|z| !z.trim().is_empty()).unwrap_or("");
    let local = match (tm, export_zone(zone)) {
        (Some(tm), Some(z)) => {
            let at = d.and_time(tm);
            match z {
                Zone::Named(tz) => local_of(&tz, at),
                Zone::Fixed(off) => local_of(&off, at),
            }
        }
        // a zone given but not known: the clock time would be taken as this PC's, maybe a
        // day off near midnight, with no word about it
        (Some(_), None) if !zone.trim().is_empty() => {
            return Err(format!("time zone {zone:?} not known"));
        }
        _ => None,
    };
    // with the seconds: trades in the same minute keep their order
    Ok(match (local, tm) {
        (Some(l), _) => (l.date_naive(), l.format("%H:%M:%S").to_string()),
        (None, Some(tm)) => (d, tm.format("%H:%M:%S").to_string()),
        (None, None) => (d, String::new()),
    })
}

/// The same trade typed in by hand: date and side match, and amount and price are
/// within 0.5 % (a hand-typed trade often has the rounded or "Now" price, and one typed
/// as a total gets an amount that is a little off the exchange's).
pub(crate) fn same(a: &Trade, b: &Trade) -> bool {
    a.date == b.date
        && a.side == b.side
        && (a.amount - b.amount).abs() <= (0.005 * a.amount.max(b.amount)).max(1e-9)
        && (a.price - b.price).abs() <= (0.005 * a.price.max(b.price)).max(0.01)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_zones() {
        let off = |z: &str| match export_zone(z) {
            Some(Zone::Fixed(o)) => Some(o.local_minus_utc()),
            _ => None,
        };
        assert_eq!(off("+01:00"), Some(3600));
        assert_eq!(off("UTC+1"), Some(3600));
        assert_eq!(off("GMT-0530"), Some(-(5 * 3600 + 1800)));
        assert!(matches!(export_zone("Europe/Brussels"), Some(Zone::Named(_))));
        assert!(export_zone("Mars").is_none());
        assert!(export_zone("+99999").is_none());
    }

    #[test]
    fn typed_trade_matches_one_row_and_equal_rows_without_id_stay() {
        let typed = Trade {
            id: 1,
            date: NaiveDate::from_ymd_opt(2026, 9, 10).unwrap(),
            time: String::new(),
            side: Side::Buy,
            amount: 0.002,
            price: 50_000.0,
            fee: 0.0,
            note: String::new(),
            ext_id: String::new(),
        };
        // no id column: two equal real buys, one of them typed in before
        let csv = "Date,Time,Type,Currency,Amount,Quote Currency,Quote Price,Status\n\
2026-09-10,10:00:00,buy,BTC,0.00199812,EUR,50010,Completed\n\
2026-09-10,11:00:00,buy,BTC,0.00199812,EUR,50010,Completed\n";
        let p = plan(csv, std::slice::from_ref(&typed), Quote::Eur).unwrap();
        assert_eq!(p.known, 1);
        assert_eq!(p.new.len(), 1);
    }

    #[test]
    fn a_fee_paid_in_btc_is_counted_in_euro_and_the_trade_marked() {
        let csv = "Timezone,Date,Time,Type,Currency,Amount,Quote Currency,Quote Price,Fee currency,Fee amount,Status,Transaction ID\n\
UTC,2026-11-05,10:00:00,buy,BTC,0.010,EUR,50000,BTC,0.0001,Completed,a\n\
UTC,2026-11-05,11:00:00,buy,BTC,0.010,EUR,50000,EUR,1.25,Completed,b\n";
        let p = plan(csv, &[], Quote::Eur).unwrap();
        assert_eq!(p.new.len(), 2, "{:?}", p.bad);
        assert_eq!(p.fee_btc, 1);
        let a = p.new.iter().find(|t| t.ext_id == "a").unwrap();
        assert!((a.fee - 5.0).abs() < 1e-9, "0.0001 BTC at 50000 = 5 euro: {}", a.fee);
        assert!(a.note.ends_with(BTC_FEE_NOTE), "{}", a.note);
        assert_eq!(p.new.iter().find(|t| t.ext_id == "b").unwrap().note, "Bitvavo import");
    }

    #[test]
    fn out_of_range_numbers_are_bad_rows_not_trades() {
        // a BTC fee that overflows to infinity, a price from a tiny amount, a huge amount
        let csv = "Timezone,Date,Time,Type,Currency,Amount,Quote Currency,Quote Price,Received / Paid Amount,Fee currency,Fee amount,Status,Transaction ID\n\
UTC,2026-11-05,10:00:00,buy,BTC,0.010,EUR,1e307,,BTC,1e305,Completed,a\n\
UTC,2026-11-05,11:00:00,buy,BTC,1e-310,EUR,,50,EUR,0,Completed,b\n\
UTC,2026-11-05,12:00:00,buy,BTC,1e9,EUR,50000,,EUR,0,Completed,c\n\
UTC,2026-11-05,13:00:00,buy,BTC,0.010,EUR,50000,,EUR,1.25,Completed,d\n";
        let p = plan(csv, &[], Quote::Eur).unwrap();
        assert_eq!(p.new.len(), 1, "{:?}", p.bad);
        assert_eq!(p.new[0].ext_id, "d");
        assert_eq!(p.bad.len(), 3, "{:?}", p.bad);
        assert!(p.new.iter().all(|t| t.amount.is_finite() && t.price.is_finite() && t.fee.is_finite()));
    }

    #[test]
    fn comma_in_a_text_column_does_not_switch_the_file() {
        // the ID holds "3,4", the numbers use dots
        let csv = "Timezone;Date;Time;Type;Currency;Amount;Quote Currency;Quote Price;Status;Transaction ID\n\
UTC;2026-11-05;10:00:00;buy;BTC;1.500;EUR;52000.5;Completed;id-3,4\n";
        let p = plan(csv, &[], Quote::Eur).unwrap();
        assert_eq!(p.new.len(), 1, "{:?}", p.bad);
        assert!((p.new[0].amount - 1.5).abs() < 1e-12);
        // a comma in a number column still switches it
        let csv = "Timezone;Date;Time;Type;Currency;Amount;Quote Currency;Quote Price;Status;Transaction ID\n\
UTC;2026-11-05;10:00:00;buy;BTC;1,5;EUR;52000,5;Completed;x\n";
        let p = plan(csv, &[], Quote::Eur).unwrap();
        assert!((p.new[0].amount - 1.5).abs() < 1e-12);
    }

    #[test]
    fn one_date_format_per_file_and_dot_decimals_in_semicolon_files() {
        let csv = "Timezone;Date;Time;Type;Currency;Amount;Quote Currency;Quote Price;Status;Transaction ID\n\
UTC;11/05/2026;10:16:01.123;buy;BTC;0.00123;EUR;52000.5;Completed;a\n\
UTC;11/24/2026;10:00:00;buy;BTC;1.500;EUR;1.300;Completed;c\n\
UTC;11/25/2026;10:00:00;buy;BTC;0.002;EUR;53000;Completed;b\n";
        let p = plan(csv, &[], Quote::Eur).unwrap();
        assert_eq!(p.new.len(), 3, "{:?}", p.bad);
        // "1.500" in a dot-decimal file is one and a half
        assert!((p.new[1].amount - 1.5).abs() < 1e-12);
        // 10:16 UTC in this PC's time zone
        let want = {
            use chrono::TimeZone;
            chrono::Utc
                .from_utc_datetime(&NaiveDate::from_ymd_opt(2026, 11, 5).unwrap().and_hms_opt(10, 16, 1).unwrap())
                .with_timezone(&Local)
        };
        assert_eq!(p.new[0].time, want.format("%H:%M:%S").to_string());
        assert_eq!(p.new[0].date, want.date_naive());
        assert!((p.new[0].amount - 0.00123).abs() < 1e-12);
        assert!((p.new[0].price - 52000.5).abs() < 1e-9);
        // a short year is not read as the year 26
        assert!(read_date("10/09/26", "%d/%m/%Y").is_none());
    }

    const APP: &str = "\u{feff}Timezone,Date,Time,Type,Currency,Amount,Quote Currency,Quote Price,Received / Paid Currency,Received / Paid Amount,Fee currency,Fee amount,Status,Transaction ID,Address\n\
Europe/Amsterdam,2026-09-10,10:15:22,deposit,EUR,500,,,,,,,Completed,dep-1,\n\
Europe/Amsterdam,2026-09-10,10:16:01,buy,BTC,0.01,EUR,52000,EUR,-520,EUR,1.30,Completed,tx-1,\n\
Europe/Amsterdam,2026-10-01,9:05:00,buy,ETH,0.2,EUR,2400,EUR,-480,EUR,1.2,Completed,tx-2,\n\
Europe/Amsterdam,2026-11-05,18:40:12,sell,BTC,-0.004,EUR,58000,EUR,232,EUR,0.58,Completed,tx-3,\n\
Europe/Amsterdam,2026-11-06,08:00:00,buy,BTC,0.001,EUR,57000,EUR,-57,EUR,0.14,Canceled,tx-4,\n\
Europe/Amsterdam,2026-11-07,08:00:00,buy,BTC,0.002,EUR,,EUR,-110,BTC,0.000005,Completed,tx-5,\n\
Europe/Amsterdam,2026-11-08,08:00:00,buy,BTC,,EUR,55000,EUR,-55,EUR,0.1,Completed,tx-6,\n";

    #[test]
    fn reads_the_app_export() {
        let p = plan(APP, &[], Quote::Eur).unwrap();
        assert_eq!(p.new.len(), 3, "{p:?}");
        assert_eq!((p.other, p.not_done, p.bad_count), (2, 1, 1));
        assert_eq!(p.bad[0].0, 8);
        let b = &p.new[0];
        assert_eq!((b.side, b.amount, b.price, b.fee), (Side::Buy, 0.01, 52000.0, 1.3));
        // the export says Europe/Amsterdam; the plan holds this machine's local time, whatever zone that is
        let want = {
            use chrono::TimeZone;
            chrono_tz::Europe::Amsterdam.with_ymd_and_hms(2026, 9, 10, 10, 16, 1).unwrap().with_timezone(&Local)
        };
        assert_eq!((b.date, b.time.as_str(), b.ext_id.as_str()), (want.date_naive(), want.format("%H:%M:%S").to_string().as_str(), "tx-1"));
        let s = &p.new[1];
        assert_eq!((s.side, s.amount, s.price), (Side::Sell, 0.004, 58000.0));
        // no quote price: from the euro paid; a BTC fee in euro
        let c = &p.new[2];
        assert!((c.price - 55000.0).abs() < 1e-6);
        assert!((c.fee - 0.275).abs() < 1e-9, "{}", c.fee);
    }

    #[test]
    fn importing_twice_adds_nothing() {
        let first = plan(APP, &[], Quote::Eur).unwrap();
        let mut log = first.new.clone();
        for (i, t) in log.iter_mut().enumerate() {
            t.id = i as u64 + 1;
        }
        let again = plan(APP, &log, Quote::Eur).unwrap();
        assert!(again.new.is_empty());
        assert_eq!(again.known, 3);
        // a trade typed in by hand before (no id) is recognised too
        let mut hand = first.new[0].clone();
        hand.ext_id.clear();
        hand.note = "first".into();
        hand.time.clear();
        let p = plan(APP, &[hand], Quote::Eur).unwrap();
        assert_eq!((p.new.len(), p.known), (2, 1));
    }

    #[test]
    fn reads_api_field_names() {
        let csv = "transactionId,executedAt,type,priceCurrency,priceAmount,sentCurrency,sentAmount,receivedCurrency,receivedAmount,feesCurrency,feesAmount,address\n\
a1,2026-11-20T09:30:00.000Z,buy,EUR,54000,EUR,162,BTC,0.003,EUR,0.41,\n\
a2,2026-11-21T09:30:00.000Z,sell,EUR,56000,BTC,0.001,EUR,56,EUR,0.14,\n\
a3,2026-11-22T09:30:00.000Z,staking,,,,,ETH,0.01,,,\n";
        let p = plan(csv, &[], Quote::Eur).unwrap();
        assert_eq!((p.new.len(), p.other), (2, 1));
        assert_eq!((p.new[0].amount, p.new[0].price, p.new[0].fee), (0.003, 54000.0, 0.41));
        assert_eq!((p.new[1].side, p.new[1].amount), (Side::Sell, 0.001));
        assert_eq!(p.new[0].ext_id, "a1");
    }

    #[test]
    fn rows_a_typed_trade_would_refuse_are_bad_rows() {
        // a zoned stamp before Bitcoin, one far ahead, and a fee above the trade's worth
        let csv = "transactionId,executedAt,type,priceCurrency,priceAmount,sentCurrency,sentAmount,receivedCurrency,receivedAmount,feesCurrency,feesAmount,address\n\
b1,2008-10-31T10:00:00.000Z,buy,EUR,54000,EUR,162,BTC,0.003,EUR,0.41,\n\
b2,2062-01-05T10:00:00.000Z,buy,EUR,54000,EUR,162,BTC,0.003,EUR,0.41,\n\
b3,2026-11-20T09:30:00.000Z,buy,EUR,60000,EUR,0.3,BTC,0.000005,EUR,0.5,\n\
b4,2026-11-21T09:30:00.000Z,buy,EUR,54000,EUR,162,BTC,0.003,EUR,0.41,\n";
        let p = plan(csv, &[], Quote::Eur).unwrap();
        assert_eq!((p.new.len(), p.bad_count), (1, 3), "{p:?}");
        assert_eq!(p.new[0].ext_id, "b4");
    }

    #[test]
    fn reads_a_spreadsheet_saved_copy() {
        let csv = "Timezone;Date;Time;Type;Currency;Amount;Quote Currency;Quote Price;Received / Paid Currency;Received / Paid Amount;Fee currency;Fee amount;Status;Transaction ID;Address\n\
Europe/Amsterdam;10/09/2026;10:16;buy;BTC;0,01;EUR;52000,5;EUR;-520,005;EUR;1,3;Completed;\"tx;1\";\n";
        let p = plan(csv, &[], Quote::Eur).unwrap();
        assert_eq!(p.new.len(), 1, "{p:?}");
        let t = &p.new[0];
        assert_eq!((t.amount, t.price, t.fee, t.ext_id.as_str()), (0.01, 52000.5, 1.3, "tx;1"));
    }

    #[test]
    fn fee_in_another_coin_is_left_out() {
        let csv = "Date,Time,Type,Currency,Amount,Quote Currency,Quote Price,Fee currency,Fee amount,Transaction ID\n\
2026-11-01,12:00:00,buy,BTC,0.01,EUR,50000,BVT,3,x1\n";
        let p = plan(csv, &[], Quote::Eur).unwrap();
        assert_eq!((p.new.len(), p.fee_skipped), (1, 1));
        assert_eq!(p.new[0].fee, 0.0);
        assert!(p.new[0].note.contains("BVT"));
    }

    #[test]
    fn comma_files_with_quoted_decimal_commas() {
        // "52000,5" shows the file's decimal comma: "1,234" is then 1.234, not 1234
        let csv = "Date,Time,Type,Currency,Amount,Quote Currency,Quote Price,Fee currency,Fee amount,Transaction ID\n\
2026-11-01,10:00:00,buy,BTC,\"1,234\",EUR,\"52000,5\",EUR,\"1,305\",x\n";
        let p = plan(csv, &[], Quote::Eur).unwrap();
        let t = &p.new[0];
        assert_eq!((t.amount, t.price, t.fee), (1.234, 52000.5, 1.305));
        // "0,123" too, and a dot-decimal cell in such a file stays dot-decimal
        let csv = "Date,Time,Type,Currency,Amount,Quote Currency,Quote Price,Fee currency,Fee amount,Transaction ID\n\
2026-11-01,10:00:00,buy,BTC,\"0,123\",EUR,52000.5,EUR,\"1,305\",x\n";
        let t = &plan(csv, &[], Quote::Eur).unwrap().new[0];
        assert_eq!((t.amount, t.price, t.fee), (0.123, 52000.5, 1.305));
        // grouped thousands only: a dot-decimal file
        let csv = "Date,Time,Type,Currency,Amount,Quote Currency,Quote Price,Fee currency,Fee amount,Transaction ID\n\
2026-11-01,10:00:00,buy,BTC,0.01,EUR,\"52,000\",EUR,1.30,x\n\
2026-11-02,10:00:00,buy,BTC,0.01,EUR,\"53,000.50\",EUR,1.30,y\n";
        let p = plan(csv, &[], Quote::Eur).unwrap();
        assert_eq!((p.new[0].price, p.new[1].price), (52000.0, 53000.5));
        assert!(comma_cell("55.000,50", ','));
        assert!(!comma_cell("1,234,567", ','));
        assert!(!comma_cell("a,bc,1", ','));
        assert!(comma_cell("1,234", ';'));
    }

    #[test]
    fn decimal_dots_in_a_decimal_comma_file() {
        let csv = "Date;Time;Type;Currency;Amount;Quote Currency;Quote Price;Fee currency;Fee amount;Transaction ID\n\
2026-11-01;10:00:00;buy;BTC;0,01;EUR;52000.5;EUR;0.5;x\n\
2026-11-02;10:00:00;buy;BTC;0,1;EUR;52,000.50;EUR;1.300;y\n";
        let p = plan(csv, &[], Quote::Eur).unwrap();
        assert_eq!((p.new[0].price, p.new[0].fee), (52000.5, 0.5));
        // "1.300" is a clean grouping of thousands in a decimal-comma file
        assert_eq!((p.new[1].price, p.new[1].fee), (52000.5, 1300.0));
    }

    #[test]
    fn grouping_comma_in_a_semicolon_file_keeps_decimal_dots() {
        let csv = "Date;Time;Type;Currency;Amount;Quote Currency;Quote Price;Fee currency;Fee amount;Transaction ID\n\
2026-11-01;10:00:00;buy;BTC;1.500;EUR;52,000.50;EUR;1.250;x\n\
;;;;;;;;;\n";
        let p = plan(csv, &[], Quote::Eur).unwrap();
        assert_eq!((p.new[0].amount, p.new[0].price, p.new[0].fee), (1.5, 52000.5, 1.25));
        assert_eq!(p.other, 0, "a row of separators is no row");
    }

    #[test]
    fn comma_and_twelve_hour_times_are_read() {
        let csv = "Timezone;Date;Time;Type;Currency;Amount;Quote Currency;Quote Price;Transaction ID\n\
UTC;2026-09-10;10:16:01,123;buy;BTC;0,01;EUR;50000;a\n\
UTC;2026-09-10;1:45:12 PM;buy;BTC;0,01;EUR;50000;b\n";
        let p = plan(csv, &[], Quote::Eur).unwrap();
        assert!(p.new.iter().all(|t| !t.time.is_empty()), "{:?}", p.new.iter().map(|t| &t.time).collect::<Vec<_>>());
    }

    #[test]
    fn newest_first_export_keeps_the_order_within_a_minute() {
        let csv = "Timezone,Date,Time,Type,Currency,Amount,Quote Currency,Quote Price,Transaction ID\n\
UTC,2026-11-02,08:00:00,buy,BTC,0.002,EUR,50000,c\n\
UTC,2026-11-01,10:00:40,sell,BTC,0.01,EUR,51000,b\n\
UTC,2026-11-01,10:00:05,buy,BTC,0.01,EUR,50000,a\n";
        let p = plan(csv, &[], Quote::Eur).unwrap();
        let ids: Vec<&str> = p.new.iter().map(|t| t.ext_id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        let mut log = p.new.clone();
        for (i, t) in log.iter_mut().enumerate() {
            t.id = i as u64 + 1;
        }
        let book = crate::trades::Book { trades: log, ..Default::default() };
        let s = crate::trades::Summary::of(book.sorted());
        assert!(!s.oversold);
        assert!((s.realised - 10.0).abs() < 1e-9, "{}", s.realised);
        // the same second, newest first: the file's order turned around
        let csv = "Date,Time,Type,Currency,Amount,Quote Currency,Quote Price,Transaction ID\n\
2026-11-01,10:00:05,sell,BTC,0.01,EUR,51000,b\n\
2026-11-01,10:00:05,buy,BTC,0.01,EUR,50000,a\n\
2026-10-30,09:00:00,buy,BTC,0.01,EUR,49000,z\n";
        let ids: Vec<String> = plan(csv, &[], Quote::Eur).unwrap().new.into_iter().map(|t| t.ext_id).collect();
        assert_eq!(ids, ["z", "a", "b"]);
    }

    #[test]
    fn rows_without_an_id_match_trades_imported_with_one() {
        let first = plan(APP, &[], Quote::Eur).unwrap().new;
        // the same trades, from a file without the id column
        let csv = "Date,Time,Type,Currency,Amount,Quote Currency,Quote Price,Fee currency,Fee amount\n\
2026-09-10,10:16:01,buy,BTC,0.01,EUR,52000,EUR,1.30\n\
2026-09-10,10:20:00,buy,BTC,0.01,EUR,52000,EUR,1.30\n";
        let p = plan(csv, &first, Quote::Eur).unwrap();
        // one stands for the imported tx-1; the second equal row is a trade of its own
        assert_eq!((p.known, p.new.len()), (1, 1));
    }

    #[test]
    fn other_files_are_refused() {
        let e = plan("name,email\nx,y\n", &[], Quote::Eur).unwrap_err();
        assert!(e.contains("name, email"));
        assert!(plan("", &[], Quote::Eur).is_err());
    }

    #[test]
    fn semicolon_files_use_a_decimal_comma() {
        let csv = "Date;Time;Type;Currency;Amount;Quote Currency;Quote Price;Fee currency;Fee amount;Status;Transaction ID\n\
2026-11-20;9:0€;buy;BTC;1,234;EUR;55.000,50;EUR;1,305;Completed;s1\n\
2026-11-21;\"9:05:00\";buy;BTC;0,002;EUR;56000;DOGE;3;Completed;\"s;2\"\n";
        let p = plan(csv, &[], Quote::Eur).unwrap();
        assert_eq!(p.new.len(), 2, "{p:?}");
        let a = &p.new[0];
        assert_eq!((a.amount, a.price, a.fee, a.time.as_str()), (1.234, 55000.5, 1.305, ""));
        // fee in another coin: read again without it, the quoted ';' kept in place
        let b = &p.new[1];
        assert_eq!((b.amount, b.fee, b.time.as_str(), b.ext_id.as_str()), (0.002, 0.0, "09:05:00", "s;2"));
        assert_eq!(p.fee_skipped, 1);
    }
}

/// One test per exchange layout, on rows shaped like the real exports (the values are made up).
#[cfg(test)]
mod exchange_files {
    use super::*;

    fn eur(csv: &str) -> Plan {
        plan(csv, &[], Quote::Eur).unwrap_or_else(|e| panic!("{e}"))
    }
    fn usd(csv: &str) -> Plan {
        plan(csv, &[], Quote::Usd).unwrap_or_else(|e| panic!("{e}"))
    }
    /// A UTC time as this PC's local date and "HH:MM:SS".
    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> (NaiveDate, String) {
        use chrono::TimeZone;
        let t = chrono::Utc
            .from_utc_datetime(&NaiveDate::from_ymd_opt(y, mo, d).unwrap().and_hms_opt(h, mi, s).unwrap())
            .with_timezone(&Local);
        (t.date_naive(), t.format("%H:%M:%S").to_string())
    }
    fn at(t: &Trade) -> (NaiveDate, String) {
        (t.date, t.time.clone())
    }
    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6 * a.abs().max(1.0)
    }

    #[test]
    fn kraken_trades() {
        let csv = r#""txid","ordertxid","pair","time","type","ordertype","price","cost","fee","vol","margin","misc","ledgers"
"TABCDE-FGHIJ-KLMNOP","OABCDE-FGHIJ-KLMNOP","XXBTZEUR","2021-03-04 10:11:12.3456","buy","limit",42000.00000,420.00000,0.67200,0.01000000,0.00000,"","LAAAAA-BBBBB-CCCCCC,LDDDDD-EEEEE-FFFFFF"
"TQRSTU-VWXYZ-ABCDEF","OQRSTU-VWXYZ-ABCDEF","XBT/EUR","2024-06-01 08:00:00.1234","sell","market",61000.00000,610.00000,2.44000,0.01000000,0.00000,"","LGGGGG-HHHHH-IIIIII"
"TQRSTU-VWXYZ-ABCDEG","OQRSTU-VWXYZ-ABCDEG","XBTUSD","2024-06-01 09:00:00","buy","market",66000,660,1.0,0.01,0,"",""
"TQRSTU-VWXYZ-ABCDEH","OQRSTU-VWXYZ-ABCDEH","XETHXXBT","2024-06-01 09:00:00","buy","market",0.05,0.005,0.0,0.1,0,"",""
"#;
        let p = eur(csv);
        assert_eq!(p.format, "Kraken trades export");
        assert_eq!((p.new.len(), p.other_currency, p.other), (2, 1, 1), "{p:?}");
        let b = &p.new[0];
        assert_eq!((b.side, b.amount, b.price, b.fee, b.ext_id.as_str()), (Side::Buy, 0.01, 42000.0, 0.672, "TABCDE-FGHIJ-KLMNOP"));
        assert_eq!(at(b), utc(2021, 3, 4, 10, 11, 12));
        assert_eq!(b.note, "Kraken import");
        assert_eq!((p.new[1].side, p.new[1].price), (Side::Sell, 61000.0));
        // the same file for a dollar log: only the BTC-USD buy
        let p = usd(csv);
        assert_eq!((p.new.len(), p.other_currency), (1, 2));
        assert_eq!(p.new[0].price, 66000.0);
    }

    #[test]
    fn coinbase_transaction_history_all_versions() {
        // 2024+: a preamble, an id, money with symbols, a negative sell quantity
        let v4 = "\u{feff}\nTransactions\nUser,Some One,8f1c\n\
ID,Timestamp,Transaction Type,Asset,Quantity Transacted,Price Currency,Price at Transaction,Subtotal,Total (inclusive of fees and/or spread),Fees and/or Spread,Notes\n\
6637ac0d7724c7009596c364,2024-05-05 10:12:01 UTC,Sell,BTC,-0.01,EUR,€59000.00,€590.00,€581.15,€8.85,Sold 0.01 BTC for €581.15 EUR\n\
6637ac0d7724c7009596c366,2024-05-07 10:00:00 UTC,Buy,BTC,0.002,EUR,\"€60,000.00\",€120.00,€121.79,€1.79,Bought 0.002 BTC for €121.79 EUR\n\
6637ac0d7724c7009596c367,2024-05-08 10:00:00 UTC,Send,BTC,-0.001,EUR,€60000.00,€60.00,€60.00,€0.00,Sent\n\
6637ac0d7724c7009596c365,2024-05-06 09:00:00 UTC,Advanced Trade Buy,BTC,0.001,EUR,€59500.00,€59.50,€59.88,€0.38,Bought 0.001 BTC for 64.38 USD on BTC-USD at 64000.00 USD/BTC\n";
        let p = eur(v4);
        assert_eq!(p.format, "Coinbase transaction history");
        // the Advanced Trade buy was on BTC-USD: not for a euro log
        assert_eq!((p.new.len(), p.other, p.other_currency), (2, 1, 1), "{p:?}");
        let s = p.new.iter().find(|t| t.side == Side::Sell).unwrap();
        assert_eq!((s.amount, s.price, s.fee, s.ext_id.as_str()), (0.01, 59000.0, 8.85, "6637ac0d7724c7009596c364"));
        assert_eq!(at(s), utc(2024, 5, 5, 10, 12, 1));
        let b = p.new.iter().find(|t| t.side == Side::Buy).unwrap();
        assert_eq!(b.price, 60000.0);
        // in a dollar log the Advanced Trade buy comes in at its own fill price; its fee
        // was in euro, the account's currency, and is left out
        let p = usd(v4);
        assert_eq!(p.new.len(), 1, "{p:?}");
        assert_eq!((p.new[0].price, p.new[0].fee, p.fee_skipped), (64000.0, 0.0, 1));
        // 2022-2023 ("Spot Price"), plain numbers, ISO times
        let v3 = "Timestamp,Transaction Type,Asset,Quantity Transacted,Spot Price Currency,Spot Price at Transaction,Subtotal,Total (inclusive of fees and/or spread),Fees and/or Spread,Notes\n\
2023-04-20T04:05:40Z,Buy,BTC,0.00011500,EUR,26500.00,3.05,4.04,0.990000,Bought 0.000115 BTC for €4.04 EUR\n";
        let t = &eur(v3).new[0];
        assert_eq!((t.amount, t.price, t.fee), (0.000115, 26500.0, 0.99));
        assert_eq!(at(t), utc(2023, 4, 20, 4, 5, 40));
        // up to 2021: the currency in the column names
        let v1 = "Timestamp,Transaction Type,Asset,Quantity Transacted,USD Spot Price at Transaction,USD Subtotal,USD Total (inclusive of fees),USD Fees,Notes\n\
2021-01-02T03:04:05Z,Buy,BTC,0.01,30000,300,302.99,2.99,Bought 0.01 BTC for $302.99 USD\n";
        let p = usd(v1);
        assert_eq!((p.new[0].price, p.new[0].fee), (30000.0, 2.99));
        assert_eq!(eur(v1).other_currency, 1);
    }

    #[test]
    fn coinbase_fills() {
        let csv = "portfolio,trade id,product,side,created at,size,size unit,price,fee,total,price/fee/total unit\n\
default,123456789,BTC-EUR,BUY,2021-05-13T10:12:44.123Z,0.01000000,BTC,42000.00,2.10,-422.10,EUR\n\
default,123456790,BTC-USD,SELL,2022-01-03T08:00:01.456Z,0.00500000,BTC,46000.00,1.15,228.85,USD\n";
        let p = eur(csv);
        assert_eq!(p.format, "Coinbase Advanced fills");
        assert_eq!((p.new.len(), p.other_currency), (1, 1));
        let t = &p.new[0];
        assert_eq!((t.side, t.amount, t.price, t.fee, t.ext_id.as_str()), (Side::Buy, 0.01, 42000.0, 2.1, "123456789"));
        assert_eq!(at(t), utc(2021, 5, 13, 10, 12, 44));
    }

    #[test]
    fn binance_spot_trades_both_layouts() {
        let csv = "Date(UTC),Pair,Side,Price,Executed,Amount,Fee\n\
2023-07-14 09:30:00,BTCEUR,BUY,\"30,000.00\",0.00100000BTC,30.00000000EUR,0.00000100BTC\n\
2023-07-14 09:31:45,BTCUSDT,SELL,\"40,000.00\",0.00200000BTC,80.00000000USDT,0.08000000USDT\n\
2023-07-15 10:00:00,BTCEUR,SELL,31000,0.001BTC,31EUR,0.0001BNB\n";
        let p = eur(csv);
        assert_eq!(p.format, "Binance spot trade history");
        // the USDT trade is against a stable coin: another coin, not a currency
        assert_eq!((p.new.len(), p.other, p.fee_btc, p.fee_skipped), (2, 1, 1, 1), "{p:?}");
        let b = &p.new[0];
        assert_eq!((b.amount, b.price), (0.001, 30000.0));
        assert!(close(b.fee, 0.000001 * 30000.0), "a BTC fee at the trade's price: {}", b.fee);
        assert!(b.note.ends_with(BTC_FEE_NOTE));
        assert!(p.new[1].note.contains("BNB"));
        let old = "Date(UTC),Market,Type,Price,Amount,Total,Fee,Fee Coin\n\
2020-05-01 12:00:00,BTCEUR,BUY,8000.00,0.010000,80.00000000,0.08,EUR\n\
24-03-08 10:15:42,BTCEUR,SELL,60000,0.001,60,0.06,EUR\n";
        let p = eur(old);
        assert_eq!(p.new.len(), 2, "{p:?}");
        assert_eq!((p.new[0].amount, p.new[0].price, p.new[0].fee), (0.01, 8000.0, 0.08));
        assert_eq!(p.new[1].date.format("%Y-%m-%d").to_string().get(..7), Some("2024-03"), "a two-digit year");
    }

    #[test]
    fn binance_us() {
        let csv = "User ID,Time,Category,Operation,Order ID,Transaction ID,Primary Asset,Realized Amount For Primary Asset,Realized Amount for Primary Asset in USD,Base Asset,Realized Amount For Base Asset,Realized Amount For Base Asset In USD,Quote Asset,Realized Amount for Quote Asset,Realized Amount for Quote Asset in USD,Fee Asset,Realized Amount for Fee Asset,Realized Amount for Fee Asset in USD,Payment Method,Withdraw Method,Additional Note\n\
12345678,2022-01-15 12:34:56,Spot Trading,Buy,987654321,123456,BTC,0.001,43.10,BTC,0.001,43.10,USD,43.10,43.10,USD,0.04,0.04,,,\n\
12345678,2022-01-16 12:00:00,Spot Trading,Sell,987654322,123457,BTC,0.001,44,BTC,0.001,44,USD,,44,BNB,0.0001,0.05,,,\n\
12345678,2022-01-17 12:00:00,Deposit,Deposit,,123458,USD,100,100,,,,,,,,,,,,\n";
        let p = usd(csv);
        assert_eq!(p.format, "Binance.US transaction history");
        assert_eq!((p.new.len(), p.other, p.fee_skipped), (2, 1, 1), "{p:?}");
        assert!(close(p.new[0].price, 43100.0));
        assert_eq!(p.new[0].fee, 0.04);
        // the quote amount only in its USD column
        assert!(close(p.new[1].price, 44000.0));
    }

    #[test]
    fn bitstamp_new_and_old() {
        let new = "ID,Account,Type,Subtype,Datetime,Amount,Amount currency,Value,Value currency,Rate,Rate currency,Fee,Fee currency,Order ID\n\
10000002,Main Account,Market,Buy,2020-03-15T09:05:00Z,0.10000000,BTC,1500.00,EUR,15000.00,EUR,3.75,EUR,100000001\n\
10000003,Main Account,Market,Sell,2021-07-01T12:00:00Z,0.10000000,BTC,2500.00,USD,25000.00,USD,7.50,USD,100000002\n\
10000004,Main Account,Deposit,,2021-07-01T12:00:00Z,100,EUR,,,,,,,\n";
        let p = eur(new);
        assert_eq!(p.format, "Bitstamp transaction history");
        assert_eq!((p.new.len(), p.other_currency, p.other), (1, 1, 1), "{p:?}");
        let t = &p.new[0];
        assert_eq!((t.amount, t.price, t.fee, t.ext_id.as_str()), (0.1, 15000.0, 3.75, "10000002"));
        assert_eq!(at(t), utc(2020, 3, 15, 9, 5, 0));
        let old = "Type,Datetime,Account,Amount,Value,Rate,Fee,Sub Type\n\
Market,\"Mar. 15, 2020, 09:05 AM\",Main Account,0.10000000 BTC,1500.00 EUR,15000.00 EUR,3.75 EUR,Buy\n\
Market,\"May 15, 2020, 01:30 PM\",Main Account,0.05000000 BTC,400.00 EUR,8000.00 EUR,1.00 EUR,Sell\n\
Market,\"Jul. 01, 2021, 12:00 PM\",Main Account,0.10000000 BTC,2500.00 USD,25000.00 USD,7.50 USD,Sell\n";
        let p = eur(old);
        assert_eq!((p.new.len(), p.other_currency), (2, 1), "{p:?}");
        assert_eq!((p.new[0].amount, p.new[0].price, p.new[0].fee), (0.1, 15000.0, 3.75));
        assert_eq!(at(&p.new[0]), utc(2020, 3, 15, 9, 5, 0));
        assert_eq!(at(&p.new[1]), utc(2020, 5, 15, 13, 30, 0), "\"May\" has no dot");
    }

    #[test]
    fn bitpanda() {
        let csv = "\"Disclaimer: All data is without guarantee, errors and changes are reserved.\"\n\
\"Some One, 1990-01-01\"\n\
someone@example.org\n\
\"Account opened at: 3/1/22, 4:46 PM\"\n\
\"Venue: Bitpanda\"\n\
\"Reported by Bitpanda GmbH\"\n\
\"Transaction ID\",Timestamp,\"Transaction Type\",In/Out,\"Amount Fiat\",Fiat,\"Amount Asset\",Asset,\"Asset market price\",\"Asset market price currency\",\"Asset class\",\"Product ID\",Fee,\"Fee asset\",Spread,\"Spread Currency\",\"Tax Fiat\"\n\
T8123f94c-2580-4129-ae62-000000000001,2022-07-02T09:19:36+02:00,buy,outgoing,250.00,EUR,0.01329013,BTC,18810.95,EUR,Cryptocurrency,1,-,-,-,-,-\n\
T8123f94c-2580-4129-ae62-000000000002,2023-01-10T14:00:00+01:00,sell,incoming,160.00,EUR,0.01000000,BTC,16000.00,EUR,Cryptocurrency,1,-,-,0.80,EUR,0.00\n\
T8123f94c-2580-4129-ae62-000000000003,2023-01-11T14:00:00+01:00,buy,outgoing,100.00,EUR,0.5,AAPL,200.00,EUR,Stock (derivative),2,-,-,-,-,-\n\
F8123f94c-2580-4129-ae62-000000000004,2023-01-12T14:00:00+01:00,deposit,incoming,500.00,EUR,-,EUR,-,-,Fiat,-,-,-,-,-,-\n";
        let p = eur(csv);
        assert_eq!(p.format, "Bitpanda transaction history");
        assert_eq!((p.new.len(), p.other), (2, 2), "{p:?}");
        let b = &p.new[0];
        assert_eq!((b.amount, b.price, b.fee), (0.01329013, 18810.95, 0.0));
        assert_eq!(at(b), utc(2022, 7, 2, 7, 19, 36));
        assert_eq!(p.new[1].side, Side::Sell);
    }

    #[test]
    fn crypto_com_app() {
        let csv = "Timestamp (UTC),Transaction Description,Currency,Amount,To Currency,To Amount,Native Currency,Native Amount,Native Amount (in USD),Transaction Kind,Transaction Hash\n\
2023-01-15 10:31:22,Buy BTC,EUR,-500.00,BTC,0.02500000,EUR,500.00,532.10,viban_purchase,\n\
2023-03-01 08:00:00,BTC -> EUR,BTC,-0.01000000,EUR,210.00,EUR,210.00,223.50,crypto_viban_exchange,\n\
2022-11-20 12:00:00,Buy BTC,BTC,0.00500000,,,EUR,80.00,82.70,crypto_purchase,\n\
2022-11-21 12:00:00,Crypto Earn,BTC,0.00000100,,,EUR,0.02,0.02,crypto_earn_interest_paid,\n";
        let p = eur(csv);
        assert_eq!(p.format, "Crypto.com app transactions");
        assert_eq!((p.new.len(), p.other), (3, 1), "{p:?}");
        let card = &p.new[0];
        assert_eq!((card.side, card.amount, card.price), (Side::Buy, 0.005, 16000.0));
        let fiat = &p.new[1];
        assert_eq!((fiat.side, fiat.amount, fiat.price), (Side::Buy, 0.025, 20000.0));
        let sold = &p.new[2];
        assert_eq!((sold.side, sold.amount, sold.price), (Side::Sell, 0.01, 21000.0));
        assert_eq!(at(sold), utc(2023, 3, 1, 8, 0, 0));
    }

    #[test]
    fn gemini_saved_as_csv() {
        let csv = "Date,Time (UTC),Type,Symbol,Specification,Liquidity Indicator,Trading Fee Rate (bps),USD Amount USD,Fee (USD) USD,USD Balance USD,BTC Amount BTC,Fee (BTC) BTC,BTC Balance BTC,Trade ID,Order ID\n\
2021-02-03,14:03:22.123,Buy,BTCUSD,Exchange,Taker,35,-370.00,-1.30,1000,0.01,,0.01,12345678901,12345678900\n\
2021-02-04,09:00:00,Credit,USD,Deposit,,,1000,,2000,,,,,\n\
,,,,,,,,,,,,,,\n";
        let p = usd(csv);
        assert_eq!(p.format, "Gemini transaction history");
        assert_eq!((p.new.len(), p.other), (1, 1), "{p:?}");
        let t = &p.new[0];
        assert_eq!((t.amount, t.price, t.fee, t.ext_id.as_str()), (0.01, 37000.0, 1.3, "12345678901"));
        assert_eq!(at(t), utc(2021, 2, 3, 14, 3, 22));
    }

    #[test]
    fn kucoin_with_the_zone_in_the_column_name() {
        let csv = "UID,Account Type,Order ID,Order Time(UTC+08:00),Symbol,Side,Order Type,Order Price,Order Amount,Avg. Filled Price,Filled Amount,Filled Volume,Filled Volume (USDT),Filled Time(UTC+08:00),Fee,Fee Currency,Tax,Status\n\
28896117,mainAccount,65ba511276bd0500070149bd,2024-01-31 14:54:26,BTC-USDT,BUY,LIMIT,42000,0.01,42000,0.01,420,420,2024-01-31 14:55:54,0.42,USDT,,deal\n\
28896117,mainAccount,65ba511276bd0500070149be,2024-02-01 09:00:00,BTC-EUR,SELL,MARKET,0,0.005,39000,0.005,195,211.2,2024-02-01 09:00:00,0.195,EUR,,deal\n\
28896117,mainAccount,65ba511276bd0500070149bf,2024-02-02 09:00:00,BTC-EUR,BUY,LIMIT,30000,0.005,0,0,0,0,2024-02-02 09:00:00,0,EUR,,cancel\n";
        let p = eur(csv);
        assert_eq!(p.format, "KuCoin spot trade history");
        assert_eq!((p.new.len(), p.other, p.not_done), (1, 1, 1), "{p:?}");
        let t = &p.new[0];
        assert_eq!((t.side, t.amount, t.price, t.fee), (Side::Sell, 0.005, 39000.0, 0.195));
        // 09:00 at UTC+8 is 01:00 UTC
        assert_eq!(at(t), utc(2024, 2, 1, 1, 0, 0));
        let old = "tradeCreatedAt,orderId,symbol,side,price,size,funds,fee,liquidity,feeCurrency,orderType\n\
2021-06-01 08:00:00,60b5e0c0,BTC-EUR,buy,30000,0.01,300,0.3,taker,EUR,market\n";
        let t = &eur(old).new[0];
        assert_eq!((t.amount, t.price, t.fee), (0.01, 30000.0, 0.3));
        assert_eq!(at(t), utc(2021, 6, 1, 0, 0, 0), "old exports are in Singapore time");
        // the fill export: two fills of one order are two trades, not one "already in the log"
        let fills = "UID,Account Type,Order ID,Symbol,Side,Order Type,Avg. Filled Price,Filled Amount,Filled Volume,Filled Volume (USDT),Filled Time(UTC+08:00),Fee,Tax,Maker/Taker,Fee Currency\n\
28896117,mainAccount,65ba511276bd0500070149bd,BTC-EUR,BUY,LIMIT,40000,0.004,160,172,2024-01-31 14:55:54,0.16,,TAKER,EUR\n\
28896117,mainAccount,65ba511276bd0500070149bd,BTC-EUR,BUY,LIMIT,40000,0.006,240,258,2024-01-31 14:55:55,0.24,,TAKER,EUR\n";
        let p = eur(fills);
        assert_eq!((p.new.len(), p.known), (2, 0), "{p:?}");
        assert!(close(p.new.iter().map(|t| t.amount).sum::<f64>(), 0.01));
    }

    #[test]
    fn okx_reads_the_coin_leg_of_each_fill() {
        let csv = "\u{feff}id,Order id,Time,Trade Type,Symbol,Action,Amount,Trading Unit,Filled Price,PnL,Fee,Fee Unit,Position Change,Position Balance,Balance Change,Balance,Balance Unit\n\
2968046098898771968,2968046098831663104,2025-10-20 10:44:26,Spot,BTC-EUR,Buy,0.06436375,EUR,95264.80000000,0.00000000,-0.00016091,BTC,0.00000000,0.00000000,0.06420284,0.12011841,BTC\n\
2968046098898771969,2968046098831663104,2025-10-20 10:44:26,Spot,BTC-EUR,Sell,6131.59977100,EUR,95264.80000000,0.00000000,0.00000000,EUR,0.00000000,0.00000000,-6131.59977100,0.09340798,EUR\n";
        let p = eur(csv);
        assert_eq!(p.format, "OKX trade history");
        assert_eq!((p.new.len(), p.other, p.fee_btc), (1, 1, 0), "{p:?}");
        let t = &p.new[0];
        assert_eq!(t.side, Side::Buy);
        // the BTC fee came off the coins received: the amount held is the balance change
        assert!(close(t.amount, 0.06420284), "{}", t.amount);
        assert!(close(t.fee, 0.00016091 * 95264.8));
        assert_eq!(t.note, "OKX import");
    }

    #[test]
    fn revolut_in_local_time() {
        let csv = "Symbol,Type,Quantity,Price,Value,Fees,Date\n\
BTC,Buy,0.00150000,€60123.45,€90.19,€1.35,\"12 May 2025, 09:19:04\"\n\
BTC,Sell - Revolut X,0.06,$97830.36,$5869.82,$5.29,\"Nov 23, 2024, 11:54:47 PM\"\n\
BTC,Buy,0.001,71000.00 CZK,71.00 CZK,1.00 CZK,\"13 May 2025, 09:19:04\"\n\
BTC,Staking reward,0.00001,€60000,€0.60,€0,\"14 May 2025, 09:19:04\"\n";
        let p = eur(csv);
        assert_eq!(p.format, "Revolut crypto statement");
        assert_eq!((p.new.len(), p.other_currency, p.other), (1, 1, 2), "{p:?}");
        let t = &p.new[0];
        assert_eq!((t.amount, t.price, t.fee), (0.0015, 60123.45, 1.35));
        assert_eq!((t.date, t.time.as_str()), (NaiveDate::from_ymd_opt(2025, 5, 12).unwrap(), "09:19:04"));
        let p = usd(csv);
        assert_eq!(p.new.len(), 1, "{p:?}");
        assert_eq!((p.new[0].side, p.new[0].price, p.new[0].time.as_str()), (Side::Sell, 97830.36, "23:54:47"));
    }

    #[test]
    fn robinhood_orders() {
        let csv = "UUID,Time Entered,Symbol,Side,Quantity,State,Order Type,Leaves Quantity,Entered Price,Average Price,Notional\n\
5f2c1b9e-0000-4000-8000-000000000001,2021-04-01T15:30:00Z,BTC,Buy,0.00123456,Filled,market,0,58000.00,58123.45,$71.76\n\
5f2c1b9e-0000-4000-8000-000000000002,2021-04-02T15:30:00Z,BTC,Sell,0.001,Canceled,limit,0.001,70000,,\n\
5f2c1b9e-0000-4000-8000-000000000003,2021-04-03T15:30:00Z,DOGE,Buy,100,Filled,market,0,0.05,0.05,($5.00)\n";
        let p = usd(csv);
        assert_eq!(p.format, "Robinhood crypto orders");
        assert_eq!((p.new.len(), p.not_done, p.other), (1, 1, 1), "{p:?}");
        assert_eq!((p.new[0].amount, p.new[0].price), (0.00123456, 58123.45));
        assert_eq!(eur(csv).other_currency, 1, "Robinhood trades in dollars");
    }

    #[test]
    fn a_generic_list() {
        let csv = "Date,Side,Amount,Price,Fee\n2026-01-02 10:00,buy,0.01,50000,1.5\n2026-01-03,sell,0.005,52000,\n";
        let p = eur(csv);
        assert_eq!(p.format, "trade list");
        assert_eq!(p.new.len(), 2, "{p:?}");
        assert_eq!((p.new[0].time.as_str(), p.new[0].fee), ("10:00:00", 1.5));
        assert_eq!(p.new[0].note, "CSV import");
    }

    #[test]
    fn partial_fills_money_legs_and_hand_made_lists() {
        // KuCoin: two fills of one order are two trades; a cancelled order that filled
        // in part bought that part
        let old = "tradeCreatedAt,orderId,symbol,side,price,size,funds,fee,liquidity,feeCurrency,orderType\n\
2024-01-31 14:55:54,60b5,BTC-EUR,buy,30000,0.01,300,0.3,taker,EUR,market\n\
2024-01-31 14:55:54,60b5,BTC-EUR,buy,30010,0.02,600.2,0.6,taker,EUR,market\n";
        assert_eq!(eur(old).new.len(), 2);
        let part = "UID,Account Type,Order ID,Order Time(UTC+08:00),Symbol,Side,Order Type,Order Price,Order Amount,Avg. Filled Price,Filled Amount,Filled Volume,Filled Volume (USDT),Filled Time(UTC+08:00),Fee,Fee Currency,Tax,Status\n\
1,mainAccount,65ba,2024-02-02 09:00:00,BTC-EUR,BUY,LIMIT,30000,0.01,30000,0.004,120,130,2024-02-02 09:00:00,0.12,EUR,,cancel\n";
        let p = eur(part);
        assert_eq!((p.new.len(), p.not_done), (1, 0), "{p:?}");
        assert_eq!(p.new[0].amount, 0.004);
        // OKX: a sell's fee is on the money leg
        let okx = "id,Order id,Time,Trade Type,Symbol,Action,Amount,Trading Unit,Filled Price,PnL,Fee,Fee Unit,Position Change,Position Balance,Balance Change,Balance,Balance Unit\n\
11,7,2025-10-20 10:44:26,Spot,BTC-EUR,Sell,0.01,BTC,95000,0,0,BTC,0,0,-0.01,0.1,BTC\n\
12,7,2025-10-20 10:44:26,Spot,BTC-EUR,Buy,950,EUR,95000,0,-0.95,EUR,0,0,949.05,1000,EUR\n";
        let p = eur(okx);
        assert_eq!((p.new.len(), p.new[0].side, p.new[0].fee), (1, Side::Sell, 0.95), "{p:?}");
        // one sell order, three fills in one second (two at one price level): each fill
        // keeps its own money leg's fee, none takes another's
        let fills = format!("{okx}\
13,7,2025-10-20 10:44:26,Spot,BTC-EUR,Sell,0.02,BTC,94000,0,0,BTC,0,0,-0.02,0.08,BTC\n\
14,7,2025-10-20 10:44:26,Spot,BTC-EUR,Buy,1880,EUR,94000,0,-1.88,EUR,0,0,1878.12,2878.12,EUR\n\
15,7,2025-10-20 10:44:26,Spot,BTC-EUR,Sell,0.03,BTC,94000,0,0,BTC,0,0,-0.03,0.05,BTC\n\
16,7,2025-10-20 10:44:26,Spot,BTC-EUR,Buy,2820,EUR,94000,0,-2.82,EUR,0,0,2817.18,5695.3,EUR\n");
        let mut fees: Vec<(f64, f64)> = eur(&fills).new.iter().map(|t| (t.amount, t.fee)).collect();
        fees.sort_by(|a, b| a.0.total_cmp(&b.0));
        assert_eq!(fees, [(0.01, 0.95), (0.02, 1.88), (0.03, 2.82)]);
        // Gemini with dollar and euro columns: a BTCEUR row reads the euro ones
        let gem = "Date,Time (UTC),Type,Symbol,USD Amount USD,Fee (USD) USD,EUR Amount EUR,Fee (EUR) EUR,BTC Amount BTC,Trade ID\n\
2021-02-03,14:03:22,Buy,BTCEUR,,,-300.00,-1.20,0.01,99\n";
        let p = eur(gem);
        assert_eq!((p.new.len(), p.new[0].price, p.new[0].fee), (1, 30000.0, 1.2), "{p:?}");
        // a hand-made list: not Binance's (UTC), its own Time column, no ids, a note
        // over two lines
        let list = "Date,Time,Pair,Side,Quantity,Price,ID,Notes\n\
2026-01-02,23:30:00,BTC-EUR,buy,0.01,50000,1,\"line one\nline two, buy 2\"\n";
        let p = plan(list, &[Trade {
            id: 1,
            date: NaiveDate::from_ymd_opt(2020, 1, 1).unwrap(),
            time: String::new(),
            side: Side::Sell,
            amount: 1.0,
            price: 1.0,
            fee: 0.0,
            note: "Bitstamp import".into(),
            ext_id: "1".into(),
        }], Quote::Eur).unwrap();
        assert_eq!(p.format, "trade list");
        assert_eq!((p.new.len(), p.bad_count, p.known), (1, 0, 0), "{p:?}");
        assert_eq!(at(&p.new[0]), (NaiveDate::from_ymd_opt(2026, 1, 2).unwrap(), "23:30:00".into()));
    }

    #[test]
    fn each_layout_is_found_by_its_own_columns() {
        // the header of every layout picks that layout, not an earlier looser one
        let heads: [(&str, Layout); 6] = [
            ("Symbol,Type,Quantity,Price,Value,Fees,Date", Layout::Revolut),
            ("Date(UTC),Pair,Side,Price,Executed,Amount,Fee", Layout::BinanceTrades),
            ("Date(UTC),Market,Type,Price,Amount,Total,Fee,Fee Coin", Layout::BinanceTradesOld),
            ("Type,Datetime,Account,Amount,Value,Rate,Fee,Sub Type", Layout::BitstampOld),
            ("ID,Type,In/Out,Amount Fiat,Fee,Fiat,Amount Asset,Asset,Status,Created at", Layout::BitpandaOld),
            ("Date,Side,Amount,Price", Layout::Generic),
        ];
        for (h, want) in heads {
            let names: Vec<String> = split(h, ',').iter().map(|n| norm(n)).collect();
            let got = Layout::ALL.iter().find_map(|&l| bind(l, &names)).map(|b| b.layout);
            assert_eq!(got, Some(want), "{h}");
        }
        assert!(known_exchanges().starts_with("Binance, Binance.US, Bitpanda, Bitstamp, Bitvavo"), "{}", known_exchanges());
    }

    #[test]
    fn cell_helpers() {
        assert_eq!(size("0.00100000BTC", false), Some(0.001));
        assert_eq!(size("1500.00 EUR", false), Some(1500.0));
        assert_eq!(size("-€590.00", false), Some(590.0));
        assert_eq!(size("€-590.00", false), Some(590.0));
        assert_eq!(size("($1,234.56)", false), Some(1234.56));
        assert_eq!(size("1e5", false), Some(100000.0));
        assert_eq!(unit_of("0.001BTC"), "BTC");
        assert_eq!(unit_of("€59000"), "EUR");
        assert_eq!(unit_of("($5.00)"), "USD");
        assert_eq!(unit_of("42"), "");
        assert_eq!(side_of("Advance Trade Sell"), Some(Side::Sell));
        assert_eq!(side_of("Sell - Revolut X"), Some(Side::Sell));
        assert_eq!(side_of("Staking reward"), None);
        assert_eq!(pair("XXBTZUSD"), Some(("BTC".into(), "USD".into())));
        assert_eq!(pair("btc_eur"), Some(("BTC".into(), "EUR".into())));
        assert_eq!(coinbase_fill("Bought 0.0001 BTC for 4.50 EUR on BTC-EUR at 45000.00 EUR/BTC"), Some(("EUR".into(), "45000.00".into())));
    }
}
