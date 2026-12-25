// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared building blocks of the locked parts (photo safe, sealed documents and
//! plugins): Argon2id key derivation, random bytes, owner-only atomic writes,
//! a password strength guess and clipboard wiping.

#![forbid(unsafe_code)]

use argon2::{Algorithm, Argon2, Params, Version};
use eframe::egui;
use std::collections::HashSet;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use zeroize::Zeroizing;

/// A copied password or user name is wiped from the clipboard after this long.
pub const CLIPBOARD_SECS: u64 = 30;
/// Shortest password the locked parts accept.
pub const MIN_PASSWORD: usize = 8;

/// Argon2id cost: memory in KiB, passes, lanes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Kdf {
    pub m_kib: u32,
    pub t: u32,
    pub p: u32,
}

/// 64 MiB, 3 passes: about a quarter of a second on a desktop.
pub const DEFAULT_KDF: Kdf = Kdf { m_kib: 64 * 1024, t: 3, p: 1 };

impl Kdf {
    /// What a header (or a card lock) read from a file may ask for: the cost is taken from
    /// the file, so a planted one asked for a gigabyte at every unlock attempt. 512 MiB,
    /// 16 passes and 8 lanes are far above anything this app writes.
    pub fn within_limits(&self) -> bool {
        self.m_kib <= 512 * 1024 && (1..=16).contains(&self.t) && (1..=8).contains(&self.p)
    }

    /// The costlier of two settings, part by part: a new password never weakens a safe's
    /// setting.
    pub fn at_least(self, other: Kdf) -> Kdf {
        Kdf { m_kib: self.m_kib.max(other.m_kib), t: self.t.max(other.t), p: self.p.max(other.p) }
    }
}

/// Empty the password fields of a safe, from memory too.
pub fn clear_typed(fields: [&mut Zeroizing<String>; 3]) {
    if fields.iter().any(|f| !f.is_empty()) {
        crate::store::forget_typed_text();
    }
    for f in fields {
        zeroize::Zeroize::zeroize(&mut **f);
    }
}

/// The key file of a safe (photos, sealed documents).
#[derive(Serialize, Deserialize)]
pub struct Header {
    pub format: String,
    pub m_kib: u32,
    pub t: u32,
    pub p: u32,
    pub salt: String,
    /// The master key, sealed with the password key.
    pub wrapped: String,
}

/// Write a safe's key file anew: a fresh salt, `master` sealed with the key from `pw`.
/// `bound`: sealed to `label` (the name-bound format; old-format files are refused from then on).
pub fn write_header(path: &Path, format: &str, label: &str, pw: &str, master: &[u8; 32], kdf: Kdf, bound: bool) -> io::Result<()> {
    let salt = random::<16>()?;
    let pk = derive(pw.as_bytes(), &salt, kdf)?;
    let wrapped = if bound { crate::crypt::seal_named(&pk, label, master)? } else { crate::crypt::seal_with(&pk, master)? };
    let h = Header {
        format: format.into(),
        m_kib: kdf.m_kib,
        t: kdf.t,
        p: kdf.p,
        salt: B64.encode(salt),
        wrapped: B64.encode(wrapped),
    };
    write_private(path, &serde_json::to_vec_pretty(&h).map_err(io::Error::other)?)
}

pub fn derive(pw: &[u8], salt: &[u8], kdf: Kdf) -> io::Result<Zeroizing<[u8; 32]>> {
    let params = Params::new(kdf.m_kib, kdf.t, kdf.p, Some(32)).map_err(|e| io::Error::other(e.to_string()))?;
    let mut key = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(pw, salt, &mut *key)
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(key)
}

pub fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(b)
}

/// Equal bytes, in a time that does not depend on where they first differ.
pub fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}


/// Write only readable by the owner, replacing the old file in one step.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_private_with(path, |f| f.write_all(bytes))
}

/// [`write_private`] for content written in pieces (a video sealed as it is read).
pub fn write_private_with(path: &Path, fill: impl FnOnce(&mut std::fs::File) -> io::Result<()>) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{}.tmp", std::process::id(), crate::store::tmp_serial()));
    let tmp = path.with_file_name(name);
    let written = (|| {
        // create_new (O_EXCL): never through a link or into a file somebody planted at the
        // guessable name, which matters in a folder the user picked (an export target)
        let open = || std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp);
        let mut f = match open() {
            // a leftover of a killed process that had this pid: it is ours to replace
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                std::fs::remove_file(&tmp)?;
                open()?
            }
            other => other?,
        };
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        fill(&mut f)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        // a full disk must not leave a temp copy (of a sealed file) behind
        // lint-allow(drop-call-result): cleanup after the write error that is returned below
        let _ = std::fs::remove_file(&tmp);
        return written;
    }
    // the rename must last over a power cut (the photo safe deletes originals after
    // this returns). The new file is in place by now: a folder sync that fails (some
    // file systems refuse it) is no failed save, else a changed password would be
    // reported as "not changed" while the file already needs the new one.
    if let Some(dir) = path.parent()
        && let Err(e) = std::fs::File::open(dir).and_then(|d| d.sync_all())
    {
        eprintln!("tempus: folder sync after saving {} failed: {e}", path.display());
    }
    Ok(())
}

/// Rough strength: estimated bits from length and kinds of characters used.
/// 0 = very weak, 1 weak, 2 fair, 3 good, 4 strong.
pub fn strength(pw: &str) -> (u8, &'static str) {
    if pw.is_empty() {
        return (0, "empty");
    }
    let mut pool = 0u32;
    if pw.chars().any(|c| c.is_ascii_lowercase()) {
        pool += 26;
    }
    if pw.chars().any(|c| c.is_ascii_uppercase()) {
        pool += 26;
    }
    if pw.chars().any(|c| c.is_ascii_digit()) {
        pool += 10;
    }
    if pw.chars().any(|c| !c.is_ascii_alphanumeric()) {
        pool += 33;
    }
    // repeated characters add little
    // (the set holds the password's characters: wiped when freed, as this runs for
    // every entry in every frame of the page)
    let distinct = crate::wipe::wiping(|| pw.chars().collect::<HashSet<_>>().len());
    let n = pw.chars().count().min(distinct * 2) as f32;
    let mut bits = n * (pool.max(2) as f32).log2();
    // short with only one or two kinds of characters ("summer2024"): easy to guess
    let kinds = [
        pw.chars().any(|c| c.is_ascii_lowercase()),
        pw.chars().any(|c| c.is_ascii_uppercase()),
        pw.chars().any(|c| c.is_ascii_digit()),
        pw.chars().any(|c| !c.is_ascii_alphanumeric()),
    ]
    .iter()
    .filter(|k| **k)
    .count();
    if pw.chars().count() < 12 && kinds <= 2 {
        bits = bits.min(44.0);
    }
    // one word with a capital, digits and a mark around it ("Password1!", "Summer2024#"):
    // all four kinds of character, and still the first thing anyone tries
    let core = pw.trim_start_matches(|c: char| !c.is_alphabetic()).trim_end_matches(|c: char| !c.is_alphabetic());
    let around = pw.chars().count() - core.chars().count();
    if !core.is_empty() && core.chars().all(char::is_alphabetic) && core.chars().count() <= 10 && around <= 5 {
        bits = bits.min(44.0);
    }
    match bits {
        b if b < 28.0 => (0, "very weak"),
        b if b < 45.0 => (1, "weak"),
        b if b < 65.0 => (2, "fair"),
        b if b < 90.0 => (3, "good"),
        _ => (4, "strong"),
    }
}

/// Clear the clipboard if it still holds the text with this hash. Only when it is read
/// and matches: a read that fails (an X11 timeout: another program owns the selection
/// and is slow) means our copy is not what is there any more, and clearing then erased
/// what the user copied since. A clipboard that cannot be opened is left as it is too.
pub fn wipe_clip(ctx: &egui::Context, hash: [u8; 32]) {
    // lint-allow(swallowed-error): no clipboard to open means nothing of ours is left in it
    let Ok(mut cb) = arboard::Clipboard::new() else { return };
    if let Ok(t) = cb.get_text().map(Zeroizing::new)
        && clip_hash(&t) == hash
        && cb.set_text(String::new()).is_err()
    {
        ctx.copy_text(String::new());
    }
}

/// Secrets copied out of a page (selected text, Ctrl+C) and wiped from the clipboard
/// `CLIPBOARD_SECS` later, or at once on lock; used by pages without Copy buttons.
#[derive(Default)]
pub struct CopyWipe {
    copied: Option<(crate::boot::Boot, [u8; 32])>,
}

impl CopyWipe {
    /// After drawing: text copied this frame (`before` = the output commands at its start).
    pub fn note(&mut self, ctx: &egui::Context, before: usize) {
        let hash = ctx.output(|o| {
            o.commands.iter().skip(before).rev().find_map(|c| match c {
                egui::OutputCommand::CopyText(t) if !t.is_empty() => Some(clip_hash(t)),
                _ => None,
            })
        });
        if let Some(h) = hash {
            self.copied = Some((crate::boot::Boot::now(), h));
        }
    }

    /// Every frame (also minimised): wipe once the time is up.
    pub fn tick(&mut self, ctx: &egui::Context) {
        if let Some((t, _)) = self.copied {
            let left = Duration::from_secs(CLIPBOARD_SECS).saturating_sub(t.elapsed());
            if left.is_zero() {
                self.wipe(ctx);
            } else {
                ctx.request_repaint_after(left);
            }
        }
    }

    pub fn wipe(&mut self, ctx: &egui::Context) {
        if let Some((_, h)) = self.copied.take() {
            wipe_clip(ctx, h);
        }
    }
}

pub fn clip_hash(s: &str) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(s.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    #[test]
    fn kdf_limits_and_the_stronger_setting_win() {
        assert!(DEFAULT_KDF.within_limits());
        assert!(Kdf { m_kib: 512 * 1024, t: 16, p: 8 }.within_limits());
        assert!(!Kdf { m_kib: 1 << 20, t: 3, p: 1 }.within_limits(), "a gigabyte is more than a planted header may ask");
        assert!(!Kdf { m_kib: 1024, t: 0, p: 1 }.within_limits());
        let strong = Kdf { m_kib: 256 * 1024, t: 5, p: 1 };
        assert_eq!(DEFAULT_KDF.at_least(strong), Kdf { m_kib: 256 * 1024, t: 5, p: 1 });
        assert_eq!(strong.at_least(DEFAULT_KDF), strong);
    }

    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn written_files_are_private_and_replaced_whole() {
        let dir = std::env::temp_dir().join(format!("tempus-secure-{}", uuid::Uuid::new_v4()));
        let p = dir.join("x.bin");
        write_private(&p, b"one").unwrap();
        write_private(&p, b"two").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        // no temp copy is left behind
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn strength_guesses() {
        assert_eq!(strength("").0, 0);
        assert!(strength("1234").0 <= 1);
        assert!(strength("summer2024").0 <= 1);
        assert!(strength("Password1!").0 <= 1, "a word with a capital, a digit and a mark is weak");
        assert!(strength("Summer2024#").0 <= 1);
        // a long phrase is not that
        assert!(strength("correct horse battery staple").0 >= 3);
        assert!(strength("aaaaaaaaaaaaaaaaaaaa").0 <= 1);
        assert_eq!(strength("q7Tz!k2Wm#9RxLp4Vb8N").0, 4);
    }

    #[test]
    fn the_same_password_and_salt_give_the_same_key_and_others_do_not() {
        let fast = Kdf { m_kib: 64, t: 1, p: 1 };
        let a = derive(b"pw", b"saltsalt", fast).unwrap();
        assert_eq!(*a, *derive(b"pw", b"saltsalt", fast).unwrap());
        assert_ne!(*a, *derive(b"pw2", b"saltsalt", fast).unwrap());
        assert_ne!(*a, *derive(b"pw", b"saltsal2", fast).unwrap());
        assert_ne!(random::<16>().unwrap(), random::<16>().unwrap());
    }
}
