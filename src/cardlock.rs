// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Card locks: a password on a dashboard card (Settings → Card locks). A locked card shows
//! a password field instead of its content until it is opened; it closes again after the
//! lock time without use, or with its Lock button.
//!
//! Only an Argon2id hash of each password is kept (in planner.json, which is itself
//! encrypted). This hides a card; the data behind it is the normal Tempus data. For text
//! that must stay sealed even with the keyring open, use Sealed documents.

#![forbid(unsafe_code)]

use crate::layout::Card;
use crate::secure::{self, Kdf};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde::{Deserialize, Serialize};
use std::io;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CardLock {
    pub card: Card,
    m_kib: u32,
    t: u32,
    p: u32,
    salt: String,
    hash: String,
    /// Keys a newer version wrote, kept as they are (else the next save here dropped them).
    #[serde(flatten, default)]
    extra: serde_json::Map<String, serde_json::Value>,
}

impl CardLock {
    pub fn new(card: Card, pw: &str, kdf: Kdf) -> io::Result<Self> {
        let salt = secure::random::<16>()?;
        let hash = secure::derive(&tagged(card, pw), &salt, kdf)?;
        Ok(Self {
            card,
            m_kib: kdf.m_kib,
            t: kdf.t,
            p: kdf.p,
            salt: B64.encode(salt),
            hash: B64.encode(*hash),
            extra: Default::default(),
        })
    }

    /// The right password? (A damaged entry never opens.)
    pub fn check(&self, pw: &str) -> bool {
        if !(Kdf { m_kib: self.m_kib, t: self.t, p: self.p }).within_limits() {
            return false;
        }
        let (Ok(salt), Ok(want)) = (B64.decode(&self.salt), B64.decode(&self.hash)) else {
            return false;
        };
        let Ok(got) = secure::derive(&tagged(self.card, pw), &salt, Kdf { m_kib: self.m_kib, t: self.t, p: self.p })
        else {
            return false;
        };
        secure::constant_eq(&want, &got[..])
    }
}

/// The card's name goes into the hash, so two cards with the same password get
/// different hashes.
fn tagged(card: Card, pw: &str) -> zeroize::Zeroizing<Vec<u8>> {
    let mut v = zeroize::Zeroizing::new(format!("planner-card-lock:{}:", lock_tag(card)).into_bytes());
    v.extend_from_slice(pw.as_bytes());
    v
}

/// The card's name in its lock hash. Fixed text, not `{card:?}`: renaming a variant
/// would otherwise make every saved lock on that card fail to open for good (removing a
/// lock needs its password too). These are the names the hashes were made with.
fn lock_tag(card: Card) -> &'static str {
    match card {
        Card::Almanac => "Almanac",
        Card::Timer => "Timer",
        Card::Weather => "Weather",
        Card::Day => "Day",
        Card::FollowUps => "FollowUps",
        Card::News => "News",
        Card::Chat => "Chat",
        Card::Plugin => "Plugin",
        Card::Trades => "Trades",
    }
}

pub fn find(locks: &[CardLock], card: Card) -> Option<&CardLock> {
    locks.iter().find(|l| l.card == card)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAST: Kdf = Kdf { m_kib: 64, t: 1, p: 1 };

    #[test]
    fn keys_of_a_newer_version_survive_a_save() {
        let mut v = serde_json::to_value(CardLock::new(Card::Day, "pw", FAST).unwrap()).unwrap();
        v["hint"] = serde_json::json!("the usual");
        let l: CardLock = serde_json::from_value(v).unwrap();
        assert!(l.check("pw"));
        assert_eq!(serde_json::to_value(&l).unwrap()["hint"], "the usual");
    }

    #[test]
    fn right_and_wrong_password() {
        let l = CardLock::new(Card::Day, "open sesame", FAST).unwrap();
        assert!(l.check("open sesame"));
        assert!(!l.check("open sesam"));
        assert!(!l.check(""));
    }

    #[test]
    fn same_password_other_card_other_hash() {
        let a = CardLock::new(Card::Day, "same one", FAST).unwrap();
        let mut b = a.clone();
        b.card = Card::News; // a hash copied onto another card must not open it
        assert!(!b.check("same one"));
    }

    #[test]
    fn damaged_never_opens() {
        let mut l = CardLock::new(Card::Chat, "pw pw pw pw", FAST).unwrap();
        l.hash = "!!".into();
        assert!(!l.check("pw pw pw pw"));
        let mut l = CardLock::new(Card::Chat, "pw pw pw pw", FAST).unwrap();
        l.t = 0;
        assert!(!l.check("pw pw pw pw"));
    }

    /// A lock on the Day card, password demo-pass-1, as JSON (for trying it in a test shell):
    /// `cargo test -- --ignored demo_lock --nocapture`
    #[test]
    #[ignore]
    fn demo_lock() {
        let l = CardLock::new(Card::Day, "demo-pass-1", FAST).unwrap();
        println!("DEMO_LOCK {}", serde_json::to_string(&l).unwrap());
    }

    #[test]
    fn tags_match_the_names_old_locks_were_made_with() {
        for card in crate::layout::ALL.into_iter().chain(crate::layout::OPTIONAL) {
            assert_eq!(lock_tag(card), format!("{card:?}"));
        }
    }

    #[test]
    fn survives_json() {
        let l = CardLock::new(Card::Timer, "a password", FAST).unwrap();
        let back: CardLock = serde_json::from_str(&serde_json::to_string(&l).unwrap()).unwrap();
        assert!(back.check("a password"));
    }
}
