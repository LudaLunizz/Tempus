// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Encryption at rest for everything Tempus saves (calendar, follow-ups, settings, chat,
//! layout, sticky notes, the photo safe's index and pictures).
//!
//! One random 256-bit data key per data folder. It lives in the GNOME keyring (Secret
//! Service, opened by your login), so Tempus and the notes start without a password, while
//! the files themselves, and every backup copy of them, are unreadable without the key.
//!
//! File format: `PLNENC2\n` + 24-byte nonce + XChaCha20-Poly1305 ciphertext (with tag);
//! the associated data names the file ("planner.json", "notes/<id>.json"), so one sealed
//! file cannot be swapped for another. `PLNENC1\n` files (no name bound) are read until
//! the dashboard has converted them once ([`upgrade_files`]); after that they are refused.
//! Plain text is only taken in by the very first start that makes the key.
//! `keycheck.bin` is a sealed known text: a key that cannot open it is the wrong key, so
//! Tempus never writes over your data with a different key.
//!
//! The recovery code (Settings → Encryption) is the same key written out; with it the data
//! can be opened again if the keyring entry is ever lost.

use crate::secure::random;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use zeroize::Zeroizing;

const MAGIC: &[u8; 8] = b"PLNENC1\n";
const MAGIC2: &[u8; 8] = b"PLNENC2\n";
const AAD: &[u8] = b"planner-file-v1";
/// The check file's text: v1 while old-format files may still be around, v2 once all
/// data files are in the new format (old ones are refused from then on).
const CHECK_TEXT: &[u8] = b"planner key check v1";
// lint-allow(version-suffix-ident): both check texts are read: keys made by older builds still carry v1
const CHECK_TEXT_V2: &[u8] = b"planner key check v2";

static KEY: OnceLock<Zeroizing<[u8; 32]>> = OnceLock::new();
/// How many plain files the first start (the one that made the key) encrypted.
static PLAIN_DONE: AtomicUsize = AtomicUsize::new(0);
/// The check file says v2: `PLNENC1` data files are refused.
static V2: AtomicBool = AtomicBool::new(false);

#[derive(Debug)]
pub enum KeyError {
    /// The keyring could not be opened.
    Keyring(String),
    /// The connection to the keyring service broke or was refused (tried a few times).
    Bus(String),
    /// The data is encrypted but the keyring has no key for it: the recovery code is needed.
    Missing,
    /// The keyring's key does not open this data.
    WrongKey,
    /// No key and no data yet: only the dashboard makes the key (see [`init_existing`]).
    NotYet,
    /// What was typed is no recovery code (a typo), said apart from a code that is
    /// simply for other data: both read "the key does not open this data".
    BadCode(String),
    Io(io::Error),
}

impl std::fmt::Display for KeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KeyError::Keyring(e) => write!(f, "the GNOME keyring cannot be used ({e})"),
            KeyError::Bus(e) => write!(f, "the GNOME keyring service cannot be reached ({e})"),
            KeyError::Missing => write!(f, "the keyring has no key for this Tempus data"),
            KeyError::WrongKey => write!(f, "the key in the keyring does not open this Tempus data"),
            KeyError::NotYet => write!(f, "there is no data key yet: start the dashboard (tempus) once, it makes the key"),
            KeyError::BadCode(why) => write!(f, "that is not a recovery code: {why}"),
            KeyError::Io(e) => write!(f, "{e}"),
        }
    }
}

pub fn is_encrypted(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC) || bytes.starts_with(MAGIC2)
}

fn aad_for(label: &str) -> Vec<u8> {
    format!("planner-file-v2|{label}").into_bytes()
}

/// Seal a data file in the v2 format, bound to its name (`label`).
fn seal_v2(key: &[u8; 32], label: &str, plain: &[u8]) -> io::Result<Vec<u8>> {
    let nonce = random::<24>()?;
    let aad = aad_for(label);
    let ct = XChaCha20Poly1305::new(Key::from_slice(key))
        .encrypt(XNonce::from_slice(&nonce), Payload { msg: plain, aad: &aad })
        .map_err(|_| io::Error::other("encryption failed"))?;
    let mut out = Vec::with_capacity(MAGIC2.len() + 24 + ct.len());
    out.extend_from_slice(MAGIC2);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Open a data file: v2 bound to `label`, or v1 while `allow_v1`.
fn open_any(key: &[u8; 32], label: &str, bytes: &[u8], allow_v1: bool) -> io::Result<Zeroizing<Vec<u8>>> {
    if bytes.starts_with(MAGIC2) {
        if bytes.len() < MAGIC2.len() + 24 + 16 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not a Tempus encrypted file"));
        }
        let (nonce, ct) = bytes[MAGIC2.len()..].split_at(24);
        let aad = aad_for(label);
        return XChaCha20Poly1305::new(Key::from_slice(key))
            .decrypt(XNonce::from_slice(nonce), Payload { msg: ct, aad: &aad })
            .map(Zeroizing::new)
            .map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "cannot be decrypted (damaged, another key, or another file's)")
            });
    }
    if bytes.starts_with(MAGIC) && !allow_v1 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "old file format, no longer accepted"));
    }
    open_with(key, bytes)
}

/// Encrypt a data file (named `label`) with the data key. Fails when [`init`] has not
/// succeeded: Tempus never writes its data in plain text.
pub fn seal_file(label: &str, plain: &[u8]) -> io::Result<Vec<u8>> {
    let key = KEY.get().ok_or_else(|| io::Error::other("the data key is not loaded"))?;
    seal_v2(key, label, plain)
}

/// Decrypt a data file named `label`.
pub fn open_file(label: &str, bytes: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
    let key = KEY.get().ok_or_else(|| io::Error::other("the data key is not loaded"))?;
    open_any(key, label, bytes, !V2.load(Ordering::SeqCst))
}

pub fn ready() -> bool {
    KEY.get().is_some()
}

fn check_file() -> PathBuf {
    crate::store::data_dir().join("keycheck.bin")
}


pub(crate) fn seal_with(key: &[u8; 32], plain: &[u8]) -> io::Result<Vec<u8>> {
    let nonce = random::<24>()?;
    let ct = XChaCha20Poly1305::new(Key::from_slice(key))
        .encrypt(XNonce::from_slice(&nonce), Payload { msg: plain, aad: AAD })
        .map_err(|_| io::Error::other("encryption failed"))?;
    let mut out = Vec::with_capacity(MAGIC.len() + 24 + ct.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Seal with a key of its own (photo safe, sealed documents), bound to the file's name
/// (`label`), so one sealed file cannot stand in for another.
pub(crate) fn seal_named(key: &[u8; 32], label: &str, plain: &[u8]) -> io::Result<Vec<u8>> {
    seal_v2(key, label, plain)
}

/// Open what [`seal_named`] wrote, or a file in the old unbound format (rewritten
/// bound the next time it is saved).
pub(crate) fn open_named(key: &[u8; 32], label: &str, bytes: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
    open_any(key, label, bytes, /* allow_v1 = */ true)
}

/// [`open_named`] for a safe whose files were all converted: the old unbound format is
/// refused (an old file put back, or one sealed file standing in for another).
pub(crate) fn open_bound(key: &[u8; 32], label: &str, bytes: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
    open_any(key, label, bytes, /* allow_v1 = */ false)
}

/// Whether `bytes` are in the old unbound format (`PLNENC1`).
pub(crate) fn is_v1(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}

pub(crate) fn open_with(key: &[u8; 32], bytes: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
    if !is_encrypted(bytes) || bytes.len() < MAGIC.len() + 24 + 16 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not a Tempus encrypted file"));
    }
    let (nonce, ct) = bytes[MAGIC.len()..].split_at(24);
    XChaCha20Poly1305::new(Key::from_slice(key))
        .decrypt(XNonce::from_slice(nonce), Payload { msg: ct, aad: AAD })
        .map(Zeroizing::new)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "cannot be decrypted (damaged or another key)"))
}


// ------------------------------------------------------------------ keyring

fn data_dir_attr() -> String {
    let d = crate::store::data_dir();
    // made first: canonicalize fails on a missing folder, and the unresolved path (a
    // symlink in it) would not match the name later starts look under
    // lint-allow(drop-call-result): a folder that cannot be made shows in canonicalize below, which keeps the plain path
    let _ = std::fs::create_dir_all(&d);
    // lint-allow(swallowed-error): no folder yet: the plain path is the same name every start looks under
    std::fs::canonicalize(&d).unwrap_or(d).display().to_string()
}

fn attributes(dir: &str) -> HashMap<&'static str, String> {
    HashMap::from([
        ("application", "planner".to_owned()),
        ("purpose", "data-key".to_owned()),
        ("data-dir", dir.to_owned()),
    ])
}

fn block_on<F: std::future::Future>(f: F) -> Result<F::Output, KeyError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| KeyError::Keyring(e.to_string()))?;
    Ok(rt.block_on(f))
}

/// An oo7 error as a [`KeyError`]. A broken or refused bus connection becomes
/// [`KeyError::Bus`] with the real OS reason: oo7 itself only says "i/o error".
fn kr_err(e: oo7::Error) -> KeyError {
    use oo7::dbus::{Error as D, ServiceError as S};
    use oo7::zbus::Error as Z;
    let io = match &e {
        oo7::Error::DBus(D::IO(io)) => Some(io.to_string()),
        oo7::Error::DBus(D::ZBus(Z::InputOutput(io)) | D::Service(S::ZBus(Z::InputOutput(io)))) => {
            Some(io.to_string())
        }
        _ => None,
    };
    match io {
        Some(why) => KeyError::Bus(why),
        None => KeyError::Keyring(e.to_string()),
    }
}

/// Runs a keyring step again, on a fresh connection, while the bus connection fails
/// (a busy or just-restarted session bus); other errors and success return at once.
fn with_retry<T>(mut step: impl FnMut() -> Result<T, KeyError>) -> Result<T, KeyError> {
    let mut wait = std::time::Duration::from_millis(250);
    for _ in 0..3 {
        match step() {
            Err(KeyError::Bus(why)) => {
                eprintln!("tempus: keyring connection failed ({why}), trying again");
                std::thread::sleep(wait);
                wait *= 2;
            }
            done => return done,
        }
    }
    step()
}

/// The key stored in the keyring for this data folder, if any.
fn keyring_get(dir: &str) -> Result<Option<Zeroizing<[u8; 32]>>, KeyError> {
    with_retry(|| keyring_get_once(dir))
}

fn keyring_get_once(dir: &str) -> Result<Option<Zeroizing<[u8; 32]>>, KeyError> {
    block_on(async {
        let kr = oo7::Keyring::new().await.map_err(kr_err)?;
        // the login keyring is normally open already; this asks only when it is locked
        if kr.is_locked().await.map_err(kr_err)? {
            kr.unlock().await.map_err(kr_err)?;
        }
        let items = kr.search_items(&attributes(dir)).await.map_err(kr_err)?;
        let Some(item) = items.first() else { return Ok(None) };
        if item.is_locked().await.map_err(kr_err)? {
            item.unlock().await.map_err(kr_err)?;
        }
        let secret = item.secret().await.map_err(kr_err)?;
        let bytes: &[u8] = secret.as_ref();
        let key: [u8; 32] = bytes
            .try_into()
            .map_err(|_| KeyError::Keyring("the stored key has the wrong length".into()))?;
        Ok(Some(Zeroizing::new(key)))
    })?
}

fn keyring_put(dir: &str, key: &[u8; 32]) -> Result<(), KeyError> {
    // safe to repeat: create_item replaces an item with the same attributes
    with_retry(|| keyring_put_once(dir, key))
}

fn keyring_put_once(dir: &str, key: &[u8; 32]) -> Result<(), KeyError> {
    block_on(async {
        let kr = oo7::Keyring::new().await.map_err(kr_err)?;
        if kr.is_locked().await.map_err(kr_err)? {
            kr.unlock().await.map_err(kr_err)?;
        }
        let label = format!("Tempus data key ({dir})");
        kr.create_item(&label, &attributes(dir), oo7::Secret::blob(key), true)
            .await
            .map_err(kr_err)
    })?
}

/// A data folder moved from `<data home>/planner` (the name before Tempus) has its key in
/// the keyring under the old path: take it when it opens this data, and store it again
/// under the new path.
fn moved_key(dir: &str) -> Result<Option<Zeroizing<[u8; 32]>>, KeyError> {
    if crate::store::data_dir_override().is_some() || !check_file().exists() {
        return Ok(None);
    }
    let old = Path::new(dir).with_file_name("planner");
    let Some(k) = keyring_get(&old.display().to_string())? else { return Ok(None) };
    let check_opens = std::fs::read(check_file()).is_ok_and(|b| open_with(&k, &b).is_ok());
    if !check_opens || !opens_data(&k) {
        return Ok(None);
    }
    keyring_put(dir, &k)?;
    Ok(Some(k))
}

/// Test hook: a fixed key from `TEMPUS_KEY_HEX`, only together with `TEMPUS_DATA_DIR`
/// (never for the real data folder).
fn test_key() -> Option<Zeroizing<[u8; 32]>> {
    // only with a real test folder (an empty TEMPUS_DATA_DIR is the normal one)
    crate::store::data_dir_override()?;
    let hex = std::env::var("TEMPUS_KEY_HEX").ok()?;
    let b = hex.as_bytes();
    if b.len() != 64 {
        return None;
    }
    let mut k = Zeroizing::new([0u8; 32]);
    for i in 0..32 {
        k[i] = u8::from_str_radix(std::str::from_utf8(&b[2 * i..2 * i + 2]).ok()?, 16).ok()?;
    }
    Some(k)
}

/// Does `key` open the data here? True when there are no sealed data files, or one of
/// them opens. A check file alone is not enough: data copied back from a backup can
/// belong to another key, and would otherwise all be set aside as damaged.
fn opens_data(key: &[u8; 32]) -> bool {
    opens_any(key, &sealed_files())
}

/// A kept copy (`.damaged-…`, `.newer-…`) is sealed under its original's name: with only
/// such a copy left, the right key must still count as right.
fn opens_any(key: &[u8; 32], files: &[PathBuf]) -> bool {
    files.is_empty()
        || files.iter().any(|p| {
            std::fs::read(p)
                .is_ok_and(|b| open_any(key, &crate::store::label_of_original(p), &b, /* allow_v1 = */ true).is_ok())
        })
}

fn write_check(key: &[u8; 32], v2: bool) -> Result<(), KeyError> {
    let text = if v2 { CHECK_TEXT_V2 } else { CHECK_TEXT };
    crate::store::write_atomic(&check_file(), &seal_with(key, text).map_err(KeyError::Io)?).map_err(KeyError::Io)?;
    V2.store(v2, Ordering::SeqCst);
    Ok(())
}

fn verify(key: &[u8; 32]) -> Result<(), KeyError> {
    match std::fs::read(check_file()) {
        Ok(b) => {
            match open_with(key, &b) {
                // a v1 check file while every data file is v2 already: an old one put
                // back (a backup); old-format files must not open again. A real mix (an
                // interrupted upgrade) stays v1 until the dashboard has converted it all
                Ok(p) if p.as_slice() == CHECK_TEXT => {
                    let files = sealed_files();
                    if !files.is_empty() && all_v2(&files) && opens_data(key) {
                        write_check(key, /* v2 = */ true)?;
                    } else {
                        V2.store(false, Ordering::SeqCst);
                    }
                }
                Ok(p) if p.as_slice() == CHECK_TEXT_V2 => V2.store(true, Ordering::SeqCst),
                _ => return Err(KeyError::WrongKey),
            }
            if opens_data(key) { Ok(()) } else { Err(KeyError::WrongKey) }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if !opens_data(key) {
                return Err(KeyError::WrongKey);
            }
            write_check(key, data_is_v2(&sealed_files()))
        }
        Err(e) => Err(KeyError::Io(e)),
    }
}

/// What a new check file says, decided from the data itself (a deleted `keycheck.bin`
/// must not let old-format files back in): v2 when there are no data files or any of
/// them is in the new format; v1 only while every one is old (the dashboard converts them).
fn data_is_v2(files: &[PathBuf]) -> bool {
    files.is_empty() || files.iter().any(|p| head(p) == Some(*MAGIC2))
}

/// Every one of `files` is in the name-bound format.
fn all_v2(files: &[PathBuf]) -> bool {
    files.iter().all(|p| head(p) == Some(*MAGIC2))
}

fn head(p: &Path) -> Option<[u8; 8]> {
    use std::io::Read as _;
    let mut h = [0u8; 8];
    // lint-allow(swallowed-error): a file too short or unreadable is simply not one of ours
    std::fs::File::open(p).and_then(|mut f| f.read_exact(&mut h)).ok().map(|_| h)
}

/// Data files sealed with the data key (main folder and notes; the photo safe and the
/// sealed documents use their own keys in their own folders).
fn sealed_files() -> Vec<PathBuf> {
    let dir = crate::store::data_dir();
    let mut out = Vec::new();
    for d in [dir.clone(), crate::store::notes_dir()] {
        // lint-allow(swallowed-error): a missing folder has no files to convert
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p == check_file() || !e.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            if head(&p).is_some_and(|h| is_encrypted(&h)) {
                out.push(p);
            }
        }
    }
    out
}

/// An exclusive lock on `keyinit.lock` in the data folder, released on drop.
fn init_lock() -> Result<std::fs::File, KeyError> {
    use std::os::fd::AsRawFd;
    let p = crate::store::data_dir().join("keyinit.lock");
    let f = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(&p)
    }
        .map_err(KeyError::Io)?;
    // short non-blocking steps, not a blocking flock: that restarts after a signal, and a
    // note waiting here (the dashboard holds the lock across the keyring prompt and the
    // file conversion) would never see `tempus quit`
    loop {
        // SAFETY: flock on a descriptor we own; LOCK_NB returns at once.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(f);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::WouldBlock {
            return Err(KeyError::Io(e));
        }
        if crate::quit::requested() {
            return Err(KeyError::Io(io::Error::new(io::ErrorKind::Interrupted, "asked to quit while waiting for the key")));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Dashboard: load the data key (or make one the first time). Call once per process
/// before any data is read or written.
pub fn init() -> Result<(), KeyError> {
    init_with(/* create = */ true)
}

/// Note processes: load the data key, never make it ([`KeyError::NotYet`] while there is
/// none). Only the dashboard makes it, because the start that makes the key is the one
/// that encrypts the plain files from before 0.9; a note process making it first would
/// leave those to be refused as plain text.
pub fn init_existing() -> Result<(), KeyError> {
    init_with(/* create = */ false)
}

fn init_with(create: bool) -> Result<(), KeyError> {
    if ready() {
        return Ok(());
    }
    let dir = data_dir_attr();
    let key = match test_key() {
        Some(k) => k,
        None => match keyring_get(&dir)? {
            Some(k) => {
                if !create {
                    // the dashboard may be busy with the files right now (first-start
                    // encryption, the v1 → v2 conversion): wait until it is done
                    drop(init_lock()?);
                }
                k
            }
            None => {
                // The dashboard and `tempus notes` start together at login: one at a
                // time here, or both make a key and one writes with a key nobody keeps.
                let lock = init_lock()?;
                let found = match keyring_get(&dir)? {
                    Some(k) => Some(k),
                    None => moved_key(&dir)?,
                };
                if let Some(k) = found {
                    verify(&k)?;
                    drop(lock);
                    let _ = KEY.set(k);
                    return Ok(());
                }
                // encrypted data here already (even with `keycheck.bin` lost): a new key
                // would set all of it aside as damaged; ask for the recovery code instead
                if check_file().exists() || !sealed_files().is_empty() {
                    return Err(KeyError::Missing);
                }
                if !create {
                    return Err(KeyError::NotYet);
                }
                let k = Zeroizing::new(random::<32>().map_err(KeyError::Io)?);
                keyring_put(&dir, &k)?;
                // only use a key the keyring really gives back
                let k = match keyring_get(&dir)? {
                    Some(back) if *back == *k => k,
                    _ => return Err(KeyError::Keyring("the new key did not come back from the keyring".into())),
                };
                verify(&k)?; // writes the check file while the lock is held
                let _ = KEY.set(k);
                // still under the lock: a note process waits for this before it reads
                PLAIN_DONE.store(encrypt_plain(), Ordering::SeqCst);
                drop(lock);
                return Ok(());
            }
        },
    };
    verify(&key)?;
    let _ = KEY.set(key);
    Ok(())
}

/// Use a recovery code: it must open this data; then it is stored in the keyring again.
pub fn restore(code: &str) -> Result<(), KeyError> {
    let key = decode_code(code).ok_or_else(|| KeyError::BadCode(code_problem(code)))?;
    if sealed_files().is_empty() && !check_file().exists() {
        return Err(KeyError::Io(io::Error::other("there is no encrypted Tempus data here")));
    }
    // the code must open the data itself; a check file from another key (data copied back
    // from a backup without it) is replaced
    if !opens_data(&key) {
        return Err(KeyError::WrongKey);
    }
    let check_ok = std::fs::read(check_file())
        .is_ok_and(|b| open_with(&key, &b).is_ok_and(|p| p.as_slice() == CHECK_TEXT || p.as_slice() == CHECK_TEXT_V2));
    if !check_ok {
        // v1 only while all of it is old (the dashboard converts that)
        write_check(&key, data_is_v2(&sealed_files()))?;
    }
    verify(&key)?;
    keyring_put(&data_dir_attr(), &key)?;
    let _ = KEY.set(key);
    Ok(())
}

// ------------------------------------------------------------------ recovery code

const B32: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// The data key as 52 characters in groups of four (no I, O, 0, 1: easy to copy by hand).
pub fn recovery_code() -> Option<Zeroizing<String>> {
    KEY.get().map(|k| encode_code(k))
}

fn encode_code(key: &[u8; 32]) -> Zeroizing<String> {
    // room for all of it up front: a String that grows frees its smaller buffer, with
    // part of the code in it, unwiped (this runs every frame while the code is shown)
    let mut chars = Zeroizing::new(String::with_capacity(56));
    let (mut acc, mut bits) = (0u32, 0u32);
    for &b in key.iter() {
        acc = (acc << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            chars.push(B32[((acc >> bits) & 31) as usize] as char);
        }
        acc &= (1 << bits) - 1;
    }
    if bits > 0 {
        chars.push(B32[((acc << (5 - bits)) & 31) as usize] as char);
    }
    let mut out = Zeroizing::new(String::with_capacity(72));
    for (i, c) in chars.chars().enumerate() {
        if i > 0 && i % 4 == 0 {
            out.push('-');
        }
        out.push(c);
    }
    out
}

/// What is wrong with a typed code, in words (it is 52 letters and digits without the
/// letters I and O and the digits 0 and 1, which are left out so they cannot be mixed up).
fn code_problem(code: &str) -> String {
    let chars: Vec<char> = code.chars().filter(|c| !matches!(c, '-' | ' ' | '\n' | '\t')).collect();
    if let Some(bad) = chars.iter().find(|c| !c.is_ascii() || !B32.contains(&(c.to_ascii_uppercase() as u8))) {
        return match bad {
            'I' | 'i' | 'O' | 'o' | '0' | '1' => {
                format!("\"{bad}\" is not used in it (the letters I and O and the digits 0 and 1 are left out: check for a mix-up)")
            }
            c => format!("\"{c}\" does not belong in it (letters and digits only)"),
        };
    }
    format!("it has {} characters, it should have 52", chars.len())
}

fn decode_code(code: &str) -> Option<Zeroizing<[u8; 32]>> {
    let mut key = Zeroizing::new([0u8; 32]);
    let (mut acc, mut bits, mut n) = (0u32, 0u32, 0usize);
    for c in code.chars().filter(|c| !matches!(c, '-' | ' ' | '\n' | '\t')) {
        if !c.is_ascii() {
            return None; // `as u8` would turn U+0141 into 'A'
        }
        let c = c.to_ascii_uppercase() as u8;
        let v = B32.iter().position(|&x| x == c)? as u32;
        acc = (acc << 5) | v;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            if n == 32 {
                return None;
            }
            key[n] = (acc >> bits) as u8;
            n += 1;
            acc &= (1 << bits) - 1;
        }
    }
    (n == 32 && acc == 0).then_some(key)
}

// ------------------------------------------------------------------ start-up

/// How many plain files (from before 0.9) this start encrypted. That happens only on
/// the first start, the one that makes the key, inside [`init`] while it holds the lock:
/// later a plain file is not ours (another program could plant one) and is refused.
pub fn encrypt_plain_files() -> usize {
    PLAIN_DONE.swap(0, Ordering::SeqCst)
}

fn encrypt_plain() -> usize {
    let dir = crate::store::data_dir();
    let mut files: Vec<PathBuf> = ["planner.json", "chat.json", "layout.json"]
        .iter()
        .map(|n| dir.join(n))
        .collect();
    if let Ok(rd) = std::fs::read_dir(crate::store::notes_dir()) {
        files.extend(
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "json")),
        );
    }
    files.iter().filter(|p| encrypt_in_place(p)).count()
}

fn encrypt_in_place(p: &Path) -> bool {
    let Ok(bytes) = std::fs::read(p) else { return false };
    if is_encrypted(&bytes) {
        return false;
    }
    let bytes = Zeroizing::new(bytes);
    match seal_file(&crate::store::label_of(p), &bytes).and_then(|s| crate::store::write_atomic(p, &s)) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("tempus: could not encrypt {} ({e})", p.display());
            false
        }
    }
}

/// Dashboard start, after [`init`]: rewrite old-format (`PLNENC1`) data files in the
/// name-bound format, then mark the check file v2 so old files are refused from then on.
/// Returns how many were converted.
pub fn upgrade_files() -> usize {
    if V2.load(Ordering::SeqCst) {
        return 0;
    }
    let Some(key) = KEY.get() else { return 0 };
    let Ok(lock) = init_lock() else { return 0 };
    let mut n = 0;
    let mut all = true;
    for p in sealed_files() {
        let Ok(b) = std::fs::read(&p) else {
            all = false;
            continue;
        };
        if !b.starts_with(MAGIC) {
            continue;
        }
        // a note that is open saves on its own (in the new format), at any moment: leave it
        // for the next start. Its lock is held while it is converted, so a note process
        // cannot save between the check below and the write.
        let Some(_note_lock) = note_lock(&p) else {
            all = false;
            continue;
        };
        // a kept copy (planner.json.newer-…) is sealed under its original's name: the way
        // back is to rename it to that name, and it must then open there
        let label = crate::store::label_of_original(&p);
        // not ours or damaged: it would not open anyway; left as it is
        // lint-allow(swallowed-error): not ours or damaged: it would not open anyway and stays as it is
        let Ok(sealed) = open_with(key, &b).and_then(|plain| seal_v2(key, &label, &plain)) else { continue };
        // a note process may have saved a newer version meanwhile: never write over it
        // lint-allow(swallowed-error): unreadable now counts as changed, so the file is kept and tried again
        if std::fs::read(&p).ok().as_deref() != Some(b.as_slice()) {
            all = false;
            continue;
        }
        match crate::store::write_atomic(&p, &sealed) {
            Ok(()) => n += 1,
            Err(e) => {
                eprintln!("tempus: could not convert {} ({e})", p.display());
                all = false;
            }
        }
    }
    if all && let Err(e) = write_check(key, /* v2 = */ true) {
        eprintln!("tempus: could not mark the data as converted ({e})");
    }
    drop(lock);
    n
}

/// For `notes/<id>.json`: the note's own lock (`notes/<id>.lock`, as its process takes it),
/// without waiting; None while the note is open. Other files need none (Some).
fn note_lock(p: &Path) -> Option<Option<std::fs::File>> {
    let notes = crate::store::notes_dir();
    if p.parent() != Some(notes.as_path()) || p.extension().is_none_or(|x| x != "json") {
        return Some(None);
    }
    let f = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(p.with_extension("lock"))
    }
    .ok()?;
    f.try_lock().ok()?;
    Some(Some(f))
}

/// Run a dialog and wait for it, but not past a quit request (`tempus quit`, logout):
/// that kills the dialog and gives `Ok(None)`.
fn ask(cmd: &mut std::process::Command) -> std::io::Result<Option<std::process::Output>> {
    use std::process::Stdio;
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    loop {
        if crate::quit::requested() {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        if child.try_wait()?.is_some() {
            return child.wait_with_output().map(Some);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Dashboard start: get the key, asking with small dialogs (zenity) when the keyring
/// cannot give it. Returns false when the user gives up (Tempus then quits, nothing written).
pub fn init_interactive() -> bool {
    loop {
        let err = match init() {
            Ok(()) => return true,
            Err(e) => e,
        };
        eprintln!("tempus: {err}");
        let missing = matches!(err, KeyError::Missing | KeyError::WrongKey);
        let text = if missing {
            format!(
                "Tempus cannot open your data: {err}.\n\nType the recovery code \
                 (Settings → Encryption → Show recovery code) to open it again."
            )
        } else if matches!(err, KeyError::Bus(_)) {
            format!(
                "Tempus cannot get its key: {err}.\n\nTry again in a moment. If it keeps \
                 failing, log out and back in (the session bus or keyring daemon is not answering)."
            )
        } else {
            format!("Tempus cannot get its key: {err}.\n\nUnlock the keyring and try again.")
        };
        // --no-markup: the error text is plain text (a "<" or "&" in a D-Bus error made the
        // dialog garbled or empty, also the one that asks for the recovery code)
        let mut cmd = crate::store::dialog(&["--question", "--title=Tempus", "--width=420", "--no-wrap", "--no-markup"]);
        cmd.arg(format!("--text={text}"))
            .args(["--ok-label=Try again", "--cancel-label=Quit"]);
        if missing {
            cmd.arg("--extra-button=Recovery code");
        }
        let out = match ask(&mut cmd) {
            Ok(Some(o)) => o,
            Ok(None) => return false, // asked to quit meanwhile
            Err(_) => return false,   // no zenity: the message is on stderr
        };
        let pressed = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if pressed == "Recovery code" {
            // the code is the data key itself: the buffer the dialog's answer is read
            // into (it grows as it is read) and every copy of it are wiped when freed
            let code = crate::wipe::wiping(|| {
                ask(&mut crate::store::dialog(&["--password", "--title=Tempus recovery code"]))
            });
            if matches!(code, Ok(None)) {
                return false;
            }
            if let Ok(Some(o)) = code {
                let failed = crate::wipe::wiping(|| {
                    let raw = Zeroizing::new(o.stdout);
                    let code = Zeroizing::new(String::from_utf8_lossy(&raw).trim().to_owned());
                    if code.is_empty() { None } else { restore(&code).err().map(|e| e.to_string()) }
                });
                if let Some(e) = failed {
                    // through ask(), like the other dialogs: a quit or logout meanwhile
                    // closes it instead of hanging until Tempus is killed
                    let shown = ask(crate::store::dialog(&["--error", "--title=Tempus", "--no-wrap", "--no-markup"])
                        .arg(format!("--text=That code did not work: {e}")));
                    if matches!(shown, Ok(None)) {
                        return false;
                    }
                }
            }
            continue;
        }
        if !out.status.success() {
            return false;
        }
    }
}

/// Tests: a fixed key for this test process.
#[cfg(test)]
pub fn set_test_key() {
    let _ = KEY.set(Zeroizing::new([42u8; 32]));
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_mistyped_recovery_code_is_said_apart() {
        let key = [9u8; 32];
        let code = encode_code(&key);
        assert!(decode_code(&code).is_some());
        // an O typed for the 0 that is not in the alphabet, a letter too many or few
        let typo = code.replacen(code.chars().find(|c| c.is_ascii_alphabetic()).unwrap(), "O", 1);
        assert!(code_problem(&typo).contains("not used"), "{}", code_problem(&typo));
        assert!(code_problem(&code[..code.len() - 3]).contains("characters"), "{}", code_problem(&code[..code.len() - 3]));
        assert!(code_problem("ABC-é").contains("does not belong"));
    }

    use super::*;

    #[test]
    fn a_dialog_answer_is_read_after_it_ends() {
        let out = ask(std::process::Command::new("echo").arg("Recovery code")).unwrap().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "Recovery code");
        assert!(out.status.success());
        assert!(ask(&mut std::process::Command::new("false")).unwrap().is_some_and(|o| !o.status.success()));
        assert!(ask(&mut std::process::Command::new("no-such-dialog-program")).is_err());
    }

    #[test]
    fn bus_io_errors_keep_their_reason_and_are_retried() {
        use oo7::dbus::{Error as D, ServiceError as S};
        use oo7::zbus::Error as Z;
        let io = || std::sync::Arc::new(io::Error::new(io::ErrorKind::ConnectionReset, "connection reset by peer"));
        let wrapped = oo7::Error::DBus(D::Service(S::ZBus(Z::InputOutput(io()))));
        assert!(matches!(kr_err(wrapped), KeyError::Bus(w) if w.contains("connection reset")));
        assert!(matches!(kr_err(oo7::Error::DBus(D::ZBus(Z::InputOutput(io())))), KeyError::Bus(_)));
        // a dismissed unlock prompt is not retried (that would ask again and again)
        assert!(matches!(kr_err(oo7::Error::DBus(D::Dismissed)), KeyError::Keyring(_)));

        let mut tries = 0;
        let r: Result<(), KeyError> = with_retry(|| {
            tries += 1;
            if tries < 3 { Err(KeyError::Bus("x".into())) } else { Ok(()) }
        });
        assert!(r.is_ok() && tries == 3);
        let mut tries = 0;
        let r: Result<(), KeyError> = with_retry(|| {
            tries += 1;
            Err(KeyError::Keyring("locked".into()))
        });
        assert!(r.is_err() && tries == 1);
    }

    #[test]
    fn seal_open_roundtrip() {
        let k = [7u8; 32];
        let s = seal_with(&k, b"hello agenda").unwrap();
        assert!(is_encrypted(&s));
        assert!(!s.windows(5).any(|w| w == b"hello"));
        assert_eq!(open_with(&k, &s).unwrap().as_slice(), b"hello agenda");
        assert!(open_with(&[8u8; 32], &s).is_err());
        let mut bad = s.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(open_with(&k, &bad).is_err());
        assert!(open_with(&k, b"{\"plain\":1}").is_err());
        assert_ne!(seal_with(&k, b"x").unwrap(), seal_with(&k, b"x").unwrap());
    }

    #[test]
    fn files_are_bound_to_their_name() {
        let k = [9u8; 32];
        let s = seal_v2(&k, "notes/a.json", b"note a").unwrap();
        assert!(is_encrypted(&s));
        assert_eq!(open_any(&k, "notes/a.json", &s, false).unwrap().as_slice(), b"note a");
        assert!(open_any(&k, "notes/b.json", &s, true).is_err(), "swapped file must not open");
        let old = seal_with(&k, b"old").unwrap();
        assert_eq!(open_any(&k, "x.json", &old, true).unwrap().as_slice(), b"old");
        assert!(open_any(&k, "x.json", &old, false).is_err(), "v1 refused after the upgrade");
    }

    #[test]
    fn check_version_comes_from_the_data() {
        let d = std::env::temp_dir().join(format!("tempus-v2check-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        let k = [3u8; 32];
        let old = d.join("planner.json");
        let new = d.join("chat.json");
        std::fs::write(&old, seal_with(&k, b"{}").unwrap()).unwrap();
        assert!(data_is_v2(&[]), "no data: v2 from the start");
        assert!(!data_is_v2(std::slice::from_ref(&old)), "only old files: v1 until converted");
        std::fs::write(&new, seal_v2(&k, "chat.json", b"{}").unwrap()).unwrap();
        assert!(data_is_v2(&[old.clone(), new.clone()]), "one new file: old ones stay refused");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_kept_copy_alone_still_proves_the_key() {
        let d = std::env::temp_dir().join(format!("tempus-keptcopy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        let k = [4u8; 32];
        let kept = d.join("planner.json.damaged-20261225-0600");
        std::fs::write(&kept, seal_v2(&k, "planner.json", b"{").unwrap()).unwrap();
        assert!(opens_any(&k, std::slice::from_ref(&kept)));
        assert!(!opens_any(&[5u8; 32], &[kept]));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn named_sealing_reads_the_old_format() {
        let k = [5u8; 32];
        let s = seal_named(&k, "photos/1.img", b"pic").unwrap();
        assert_eq!(open_named(&k, "photos/1.img", &s).unwrap().as_slice(), b"pic");
        assert!(open_named(&k, "photos/2.img", &s).is_err(), "bound to its name");
        assert!(open_with(&k, &s).is_err());
        let old = seal_with(&k, b"old pic").unwrap();
        assert_eq!(open_named(&k, "photos/1.img", &old).unwrap().as_slice(), b"old pic");
    }

    #[test]
    fn recovery_code_roundtrip() {
        let mut k = [0u8; 32];
        for (i, b) in k.iter_mut().enumerate() {
            *b = (i * 37 + 11) as u8;
        }
        let code = encode_code(&k);
        assert_eq!(code.chars().filter(|c| *c != '-').count(), 52);
        assert_eq!(*decode_code(&code).unwrap(), k);
        assert_eq!(*decode_code(&code.to_lowercase().replace('-', " ")).unwrap(), k);
        assert!(decode_code(&code[..code.len() - 2]).is_none());
        assert!(decode_code("I0").is_none());
    }
}
