// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Data model and on-disk storage.
//!
//! Everything lives in `$TEMPUS_DATA_DIR` or `$XDG_DATA_HOME/tempus`
//! (usually `~/.local/share/tempus`):
//!
//! * `planner.json`  calendar entries, follow-ups, settings (written by the dashboard only)
//! * `chat.json`     chat history and session ids (dashboard only)
//! * `notes/<id>.json` one file per sticky note (written by that note's own process)
//!
//! Writes are atomic (temp file + rename), so a crash or power cut never leaves half a file.
//! Every file is encrypted with the data key from the keyring (see `crypt`); plain files
//! from before 0.9 are still read and are encrypted on the next start.

#![forbid(unsafe_code)]

use chrono::{Months, NaiveDate};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// `TEMPUS_DATA_DIR`, when set to something: an empty one (`=$UNSET_VAR`) would be
/// the current folder, where a new key and empty data would be made.
pub fn data_dir_override() -> Option<std::ffi::OsString> {
    std::env::var_os("TEMPUS_DATA_DIR").filter(|d| !d.is_empty())
}

pub fn data_dir() -> PathBuf {
    if let Some(dir) = data_dir_override() {
        return PathBuf::from(dir);
    }
    in_data_home(dirs::data_dir().unwrap_or_else(|| PathBuf::from(".local/share")))
}

/// `tempus` in the data home, or `planner` (the name before Tempus) while that is still
/// the only one: install.sh moves it once every window is closed. keycheck.bin makes
/// sure that `planner` is ours and not another program's.
fn in_data_home(home: PathBuf) -> PathBuf {
    let (new, old) = (home.join("tempus"), home.join("planner"));
    if !new.exists() && old.join("keycheck.bin").exists() { old } else { new }
}

/// The data folder another process uses, from its environment (`env` looks a name up
/// there): the same rules as [`data_dir`] and the `dirs` crate (`XDG_DATA_HOME` only
/// when absolute, else `$HOME/.local/share`).
pub fn data_dir_in(env: impl Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    if let Some(dir) = env("TEMPUS_DATA_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    in_data_home(
        env("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env("HOME").filter(|h| !h.is_empty()).map(|h| PathBuf::from(h).join(".local/share")))
            .or_else(dirs::data_dir)
            .unwrap_or_else(|| PathBuf::from(".local/share")),
    )
}

pub fn notes_dir() -> PathBuf {
    data_dir().join("notes")
}

/// Make the data folder owner-only: the folder (and the ones in it) 0700, every file
/// without group/other bits (the owner's own bits stay, so a script keeps its execute
/// bit). Run at every start, so files from older versions (0664) get closed too.
/// The chat CLIs' working folder itself is closed, but what they keep inside it is left
/// alone. Not via umask: that would also reach the programs Tempus starts (chat CLIs,
/// xdg-open), and the files they make are none of Tempus's business.
pub fn make_data_private() -> io::Result<()> {
    let dir = data_dir();
    fs::create_dir_all(&dir)?;
    if foreign_folder(&dir) {
        eprintln!("tempus: {} is not a Tempus data folder (no planner.json, keycheck.bin, chat.json or notes in it): permissions left alone", dir.display());
        return Ok(());
    }
    make_private(&dir, &chat_workdir());
    Ok(())
}

/// A `TEMPUS_DATA_DIR` that points at somebody else's folder (`$HOME`, `/tmp`, Documents):
/// it has files in it but none of ours. Closing its permissions or sweeping it for temp
/// files would reach far beyond Tempus's own data. The default folder and an empty or new
/// one are never foreign.
fn foreign_folder(dir: &Path) -> bool {
    data_dir_override().is_some() && has_foreign_content(dir)
}

fn has_foreign_content(dir: &Path) -> bool {
    let Ok(mut rd) = fs::read_dir(dir) else { return false };
    if rd.next().is_none() {
        return false;
    }
    !["planner.json", "keycheck.bin", "chat.json", "notes", "chat-workdir"].iter().any(|n| dir.join(n).exists())
}

/// [`make_data_private`] for `dir`, not going into `skip`. A file that cannot be changed
/// is reported and the rest still done. Links are never followed.
fn make_private(dir: &Path, skip: &Path) {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    let report = |p: &Path, e: io::Error| eprintln!("tempus: cannot make {} owner-only: {e}", p.display());
    if let Err(e) = fs::set_permissions(dir, fs::Permissions::from_mode(0o700)) {
        report(dir, e);
    }
    if dir == skip {
        return;
    }
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => return report(dir, e),
    };
    for entry in rd {
        let entry = match entry {
            Ok(x) => x,
            Err(e) => {
                report(dir, e);
                continue;
            }
        };
        let path = entry.path();
        // DirEntry::metadata does not follow links: never touch anything outside
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(e) => {
                report(&path, e);
                continue;
            }
        };
        let ft = meta.file_type();
        let mode = meta.permissions().mode();
        if ft.is_dir() {
            make_private(&path, skip);
        } else if (ft.is_file() || ft.is_socket())
            && mode & 0o077 != 0
            && let Err(e) = fs::set_permissions(&path, fs::Permissions::from_mode(mode & 0o700))
        {
            report(&path, e);
        }
    }
}

pub fn tempus_file() -> PathBuf {
    data_dir().join("planner.json")
}

pub fn chat_file() -> PathBuf {
    data_dir().join("chat.json")
}

/// Working directory for the chat CLIs, so their sessions stay apart from real projects.
pub fn chat_workdir() -> PathBuf {
    data_dir().join("chat-workdir")
}

/// An empty password field with room reserved: typing never makes the String grow,
/// so no freed, unwiped buffer holds part of the password (`zeroize` keeps the room).
pub fn secret_field() -> zeroize::Zeroizing<String> {
    zeroize::Zeroizing::new(String::with_capacity(256))
}

static FORGET_TYPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Ask for egui's own copies of typed text (every text field keeps an undo history of
/// plain text, also password fields) to be dropped at the end of this frame: after an
/// unlock attempt and when something with secrets locks.
pub fn forget_typed_text() {
    FORGET_TYPED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the user did something in the window since `who` last asked (for the
/// "lock after N min without use" timers, which run from `logic`). Only a full egui pass
/// brings new input: while the window is minimised eframe runs `logic` alone, and the
/// input then still holds the events of the last full frame (the click on Minimise),
/// which counted as use at every tick and kept a card or safe open for ever.
pub fn used_now(ctx: &egui::Context, who: &'static str) -> bool {
    // the input's time moves on with every full pass and stands still in `logic`-only
    // runs (the pass counters only go up at the end of a pass: the first frame after the
    // window came back would look stale, and its click be lost)
    let (time, active) = ctx.input(|i| (i.time.to_bits(), !i.events.is_empty() || i.pointer.is_moving()));
    let id = egui::Id::unique(("tempus-used-input", who));
    let fresh = ctx.data_mut(|d| {
        let last = d.get_temp::<u64>(id);
        d.insert_temp(id, time);
        last != Some(time)
    });
    fresh && active
}

/// Call once per frame (dashboard `logic`).
pub fn apply_forget_typed_text(ctx: &egui::Context) {
    if FORGET_TYPED.swap(false, std::sync::atomic::Ordering::Relaxed) {
        // their undo history is plain typed text: wiped as it is freed
        crate::wipe::wiping(|| ctx.data_mut(|d| d.remove_by_type::<egui::text_edit::TextEditState>()));
    }
}

/// A number that is different on every call in this process, for temp file names.
pub fn tmp_serial() -> u64 {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Remove the temp files of saves that were cut off (`<name>.<pid>[.<n>].tmp`, left when a
/// process was killed between creating the file and renaming it; in the photo folder
/// that can be a whole sealed picture). Only those of a process that is gone and older
/// than ten minutes, in the data folder and the folders directly under it.
pub fn sweep_stale_tmp() -> usize {
    let dir = data_dir();
    if foreign_folder(&dir) {
        return 0;
    }
    sweep_stale_tmp_in(&dir)
}

fn sweep_stale_tmp_in(root: &Path) -> usize {
    fn pid_of(name: &str) -> Option<u32> {
        let stem = name.strip_suffix(".tmp")?;
        let mut parts = stem.rsplit('.');
        let last = parts.next()?;
        let before = parts.next()?;
        // `.<pid>.<n>` (this build) or `.<pid>` (older ones)
        match before.parse::<u32>() {
            Ok(pid) if last.parse::<u64>().is_ok() => Some(pid),
            _ => last.parse::<u32>().ok(),
        }
    }
    fn sweep(dir: &Path, depth: u8, skip: &Path) -> usize {
        let Ok(rd) = fs::read_dir(dir) else { return 0 };
        let mut n = 0;
        for e in rd.flatten() {
            let path = e.path();
            // lint-allow(swallowed-error): a file removed meanwhile has nothing left to sweep
            let Ok(meta) = fs::symlink_metadata(&path) else { continue };
            if meta.is_dir() {
                // the chat programs' own folder: their files are theirs (a
                // "report.20261130.tmp" of opencode is no save of ours)
                if depth > 0 && path != skip {
                    n += sweep(&path, depth - 1, skip);
                }
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(pid) = pid_of(&name) else { continue };
            let old = meta.modified().ok().and_then(|m| m.elapsed().ok()).is_some_and(|a| a > std::time::Duration::from_secs(600));
            if meta.is_file() && old && pid != std::process::id() && !Path::new(&format!("/proc/{pid}")).exists() && fs::remove_file(&path).is_ok() {
                n += 1;
            }
        }
        n
    }
    sweep(root, 2, &root.join("chat-workdir"))
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    // per process and per write: an old and a new note process, or two threads of this
    // one, may save the same file at once
    tmp_name.push(format!(".{}.{}.tmp", std::process::id(), tmp_serial()));
    let tmp = path.with_file_name(tmp_name);
    let written = (|| {
        let mut f = {
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?
        };
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if written.is_err() {
        // a full disk must not leave one more temp file behind per failed save
        // lint-allow(drop-call-result): cleanup after the write error that is returned below
        let _ = fs::remove_file(&tmp);
        return written;
    }
    // make the rename itself last over a power cut
    if let Some(parent) = path.parent()
        && let Ok(d) = fs::File::open(parent)
    {
        // lint-allow(drop-call-result): the rename is done; a folder sync is extra safety some file systems refuse
        let _ = d.sync_all();
    }
    Ok(())
}

/// An outside program (a dialog, a player, notify-send, the chat CLIs): the test key
/// `TEMPUS_KEY_HEX` is not passed on (only note processes of our own need it).
pub fn foreign(cmd: &mut std::process::Command) -> &mut std::process::Command {
    // Tempus runs on XWayland on purpose (its windows come back where they were);
    // a file dialog, video player or chat program has no reason to, and is blurry there
    // on a scaled screen
    if let Some(w) = WAYLAND_DISPLAY.get() {
        cmd.env("WAYLAND_DISPLAY", w);
    }
    cmd.env_remove("TEMPUS_KEY_HEX")
}

/// WAYLAND_DISPLAY as the session had it, before Tempus dropped it for itself.
pub(crate) static WAYLAND_DISPLAY: std::sync::OnceLock<std::ffi::OsString> = std::sync::OnceLock::new();

/// A file dialog: an outside program that goes with Tempus.
pub fn dialog(args: &[&str]) -> std::process::Command {
    let mut c = std::process::Command::new("zenity");
    c.args(args);
    crate::quit::dies_with_us(foreign(&mut c));
    c
}

/// Start a helper process and wait for it on a small thread, so it does not stay
/// behind as a zombie of this (long-running) process.
pub fn spawn_reaped(cmd: &mut std::process::Command) -> io::Result<()> {
    spawn_watched(cmd).map(|_| ())
}

/// Like [`spawn_reaped`]: the child's pid, and a flag that turns true once it exited.
pub fn spawn_watched(cmd: &mut std::process::Command) -> io::Result<(u32, std::sync::Arc<std::sync::atomic::AtomicBool>)> {
    // (not `foreign`: note processes of our own are started through here too)
    let mut child = cmd.spawn()?;
    let pid = child.id();
    let gone = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = gone.clone();
    std::thread::spawn(move || {
        let _ = child.wait();
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    Ok((pid, gone))
}

pub fn save_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let bytes = to_json_private(value)?;
    write_atomic(path, &crate::crypt::seal_file(&label_of(path), &bytes)?)
}

/// `value` as JSON, in a buffer that is wiped when dropped. Its size is counted first,
/// so the buffer never has to grow: a growing Vec frees its old (unwiped) copy.
pub fn to_json_private<T: Serialize + ?Sized>(value: &T) -> io::Result<zeroize::Zeroizing<Vec<u8>>> {
    struct Count(usize);
    impl Write for Count {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0 += b.len();
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut n = Count(0);
    serde_json::to_writer(&mut n, value).map_err(io::Error::other)?;
    let mut buf = zeroize::Zeroizing::new(Vec::with_capacity(n.0 + 64));
    serde_json::to_writer(&mut *buf, value).map_err(io::Error::other)?;
    Ok(buf)
}

/// The name a data file's encryption is bound to: its path inside the data folder
/// ("planner.json", "notes/ab12.json"), else its file name.
pub fn label_of(path: &Path) -> String {
    match path.strip_prefix(data_dir()) {
        Ok(rel) => rel.to_string_lossy().into_owned(),
        Err(_) => path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
    }
}

/// The label of the file a kept copy (`<name>.newer-…`, `<name>.damaged-…`) was made
/// of: the copy is to be renamed back to that name, so it must open under it.
pub fn label_of_original(path: &Path) -> String {
    let l = label_of(path);
    match [".newer-", ".damaged-"].iter().filter_map(|m| l.rfind(m)).max() {
        Some(at) => l[..at].to_owned(),
        None => l,
    }
}

/// Read a data file, decrypting it. A file that cannot be decrypted, or one in plain
/// text (Tempus never writes those; the first start encrypts old ones), gives
/// `InvalidData`.
pub fn read_file(path: &Path) -> io::Result<zeroize::Zeroizing<Vec<u8>>> {
    let bytes = fs::read(path)?;
    if crate::crypt::is_encrypted(&bytes) {
        crate::crypt::open_file(&label_of(path), &bytes)
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidData, "a plain-text file, not written by Tempus"))
    }
}

/// Move a file that cannot be used to `<name>.damaged-<timestamp>` (never deleted),
/// so the default that replaces it does not destroy it.
/// An error when the file could not be moved: then the caller must not go on with a
/// default, which would be saved over the damaged file.
pub fn keep_aside(path: &Path, why: &str) -> io::Result<()> {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    // never over an older damaged copy (two in the same second)
    let aside = (0..100)
        .map(|n| {
            let mut name = path.file_name().unwrap_or_default().to_os_string();
            name.push(format!(".damaged-{stamp}"));
            if n > 0 {
                name.push(format!("-{n}"));
            }
            path.with_file_name(name)
        })
        .find(|p| fs::symlink_metadata(p).is_err())
        .ok_or_else(|| io::Error::other("no free name for the damaged copy"))?;
    eprintln!("tempus: {} could not be used ({why}); kept as {}", path.display(), aside.display());
    fs::rename(path, &aside).inspect_err(|e| {
        eprintln!("tempus: cannot move {} aside ({e})", path.display());
    })
}

/// Sort key for an entry's free-text time: all-day (empty) first, then real times in
/// time order ("9:00" before "14:30"; also "9", "9.30", "9h30", "10u30", "14:30-15:00"), then
/// other text alphabetically.
pub fn time_key(s: &str) -> (u8, u32, String) {
    let t = s.trim();
    if t.is_empty() {
        return (0, 0, String::new());
    }
    match parse_clock(t) {
        Some(min) => (1, min, t.to_owned()),
        None => (2, 0, t.to_lowercase()),
    }
}

/// Minutes after midnight of a leading "H", "HH:MM", "H.MM" or "HhMM".
fn parse_clock(t: &str) -> Option<u32> {
    let b = t.as_bytes();
    let hl = b.iter().take_while(|c| c.is_ascii_digit()).count();
    if hl == 0 || hl > 2 {
        return None;
    }
    let h: u32 = t[..hl].parse().ok()?;
    let rest = &b[hl..];
    // "2:30pm", "12:15 AM": the 12-hour clock (12 am is 0, 1-11 pm get 12 added)
    // (only as a word of its own: "12:00 Amy" or "12:30 Amsterdam" is no 12 am)
    let meridiem = |tail: &[u8]| -> Option<bool> {
        let skip = tail.iter().take_while(|c| **c == b' ').count();
        // "p.m." and "a.m." too: the dots say nothing, so read past them
        let tail: Vec<u8> = tail[skip..].iter().copied().filter(|c| *c != b'.').collect();
        let two = tail.get(..2)?.to_ascii_lowercase();
        let after = tail.get(2).copied().unwrap_or(b' ');
        if after.is_ascii_alphabetic() {
            return None;
        }
        match two.as_slice() {
            b"pm" => Some(true),
            b"am" => Some(false),
            _ => None,
        }
    };
    let (min, tail): (u32, &[u8]) = match rest {
        [b':' | b'.' | b'h' | b'H' | b'u' | b'U', m1, m2, tail @ ..] if m1.is_ascii_digit() && m2.is_ascii_digit() => {
            (u32::from(m1 - b'0') * 10 + u32::from(m2 - b'0'), tail)
        }
        // "9", "9h", "10u", "9 uur", "9-10": the hour alone
        [] | [b'h' | b'H' | b'u' | b'U', ..] | [b' ' | b'-', ..] => (0, rest),
        [b'p' | b'P' | b'a' | b'A', b'm' | b'M', ..] => (0, rest),
        _ => return None,
    };
    let h = match meridiem(tail) {
        Some(pm) if (1..=12).contains(&h) => h % 12 + if pm { 12 } else { 0 },
        _ => h,
    };
    (h < 24 && min < 60).then_some(h * 60 + min)
}

/// Load a JSON file. A missing file gives the default; a damaged file is kept aside
/// as `<name>.damaged-<timestamp>` (never deleted) and the default is used.
/// A file that exists but cannot be read (permissions, I/O error) stops the program:
/// carrying on with the default would save it over the real data.
pub fn load_json<T: DeserializeOwned + Default>(path: &Path) -> T {
    try_load_json(path).unwrap_or_else(|e| {
        eprintln!("tempus: cannot read {} ({e}); stopping so it is not overwritten", path.display());
        std::process::exit(1);
    })
}

/// Like [`load_json`], but an unreadable file is an error instead of the end of the program.
pub fn try_load_json<T: DeserializeOwned + Default>(path: &Path) -> io::Result<T> {
    if !crate::crypt::ready() {
        // never read and then save over data without the key
        return Err(io::Error::other("the data key is not loaded"));
    }
    Ok(match read_file(path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => {
                keep_aside(path, &e.to_string())?;
                T::default()
            }
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => T::default(),
        // the key is checked at start, so this file itself is damaged
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            keep_aside(path, &e.to_string())?;
            T::default()
        }
        Err(e) => return Err(e),
    })
}

// ---------------------------------------------------------------- tempus data

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct TempusData {
    pub version: u32,
    pub next_id: u64,
    #[serde(deserialize_with = "lenient_list")]
    pub entries: Vec<Entry>,
    #[serde(deserialize_with = "lenient_list")]
    pub followups: Vec<FollowUp>,
    #[serde(deserialize_with = "lenient_settings")]
    pub settings: Settings,
    /// Keys this build does not know (written by a newer one): kept and written back,
    /// so going back to an older build and forward again loses nothing.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

// Set when lenient_list or lenient_settings left something out; TempusData::load
// then keeps a copy of the file as it was.
thread_local! {
    static SETTINGS_DROPPED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether `lenient_list` (or a lenient setting) left something out since the last call;
/// clears the mark.
pub(crate) fn take_dropped() -> bool {
    SETTINGS_DROPPED.replace(false)
}

/// A list read item by item: one item that cannot be read (a date like 2026-02-30, an id
/// of -1, a wrong type from a hand edit) is left out and the rest stays, instead of the
/// whole planner.json being set aside as damaged and Tempus starting empty. The
/// file as it was is kept (the same copy as for a dropped setting).
pub(crate) fn lenient_list<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: DeserializeOwned,
{
    // a `null` list (a hand edit) is an empty one, not a reason to set the file aside
    let items = Option::<Vec<serde_json::Value>>::deserialize(d)?.unwrap_or_default();
    let mut out = Vec::with_capacity(items.len());
    for it in items {
        match T::deserialize(&it) {
            Ok(v) => out.push(v),
            Err(e) => {
                eprintln!("tempus: an item that cannot be read was left out ({e})");
                SETTINGS_DROPPED.set(true);
            }
        }
    }
    Ok(out)
}

/// Settings read value by value. One value this build does not know (an option of a
/// newer build, a lock on a card added later, a `null` zoom) costs that value only: the
/// whole planner.json, entries and follow-ups included, would otherwise be set aside as
/// damaged and Tempus would start empty. A list keeps the items it understands, so
/// the other card locks stay.
fn lenient_settings<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Settings, D::Error> {
    use serde_json::{Map, Value};
    let v = Value::deserialize(d)?;
    if let Ok(s) = Settings::deserialize(&v) {
        return Ok(s);
    }
    let fits = |m: &Map<String, Value>| Settings::deserialize(&Value::Object(m.clone())).is_ok();
    let mut good = Map::new();
    if let Value::Object(map) = v {
        for (k, val) in map {
            let mut trial = good.clone();
            trial.insert(k.clone(), val.clone());
            if fits(&trial) {
                good = trial;
                continue;
            }
            SETTINGS_DROPPED.set(true);
            if let Value::Array(items) = val {
                let kept: Vec<Value> = items
                    .into_iter()
                    .filter(|it| {
                        let mut t = good.clone();
                        t.insert(k.clone(), Value::Array(vec![it.clone()]));
                        fits(&t)
                    })
                    .collect();
                eprintln!("tempus: setting {k}: an item this build does not know was left out");
                good.insert(k, Value::Array(kept));
            } else {
                eprintln!("tempus: setting {k} is not understood by this build; its default is used");
            }
        }
    } else {
        SETTINGS_DROPPED.set(true);
        eprintln!("tempus: the settings are not understood by this build; defaults are used");
    }
    Settings::deserialize(&Value::Object(good)).map_err(serde::de::Error::custom)
}

/// Copy `path` to `<name>.newer-<timestamp>` (the encrypted bytes as they are), for a
/// file whose settings this build could not all read: the next save leaves those out.
/// Rename the copy back to planner.json to use it with the newer build again.
pub fn keep_copy(path: &Path) {
    if !try_keep_copy(path) {
        // saving now would drop those values for good: planner.json is left alone
        // until a copy could be made (see `TempusData::save_if_changed`)
        COPY_FAILED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A copy of the file as the newer build wrote it could not be made: no save of
/// planner.json until it can, as that save would leave the unknown values out.
static COPY_FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn try_keep_copy(path: &Path) -> bool {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".newer-{stamp}"));
    let copy = path.with_file_name(name);
    if fs::symlink_metadata(&copy).is_ok() {
        return true; // one copy a second is plenty
    }
    match fs::read(path).and_then(|b| write_atomic(&copy, &b)) {
        // the file is gone (set aside as damaged, removed by hand): nothing left to protect
        Err(e) if e.kind() == io::ErrorKind::NotFound => true,
        Ok(()) => {
            eprintln!("tempus: the file as it was is kept as {}", copy.display());
            true
        }
        Err(e) => {
            eprintln!("tempus: cannot keep a copy of {} ({e})", path.display());
            false
        }
    }
}

/// A calendar entry on one day.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Entry {
    pub id: u64,
    pub date: NaiveDate,
    /// Free text such as "14:30"; sorted by [`time_key`], empty = all day.
    pub time: String,
    pub title: String,
    pub notes: String,
    pub done: bool,
    /// Keys this build does not know (written by a newer one): kept and written back,
    /// so going back to an older build and forward again loses nothing.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Something to follow up on, with one or more planned dates.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct FollowUp {
    pub id: u64,
    pub title: String,
    pub notes: String,
    pub dates: Vec<Planned>,
    /// Keys this build does not know (written by a newer one): kept and written back,
    /// so going back to an older build and forward again loses nothing.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Planned {
    pub date: NaiveDate,
    pub done: bool,
    /// Keys a newer build wrote: kept and written back.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Backend {
    #[default]
    OpenCode,
    Claude,
}

impl Backend {
    pub fn label(self) -> &'static str {
        match self {
            Backend::OpenCode => "opencode",
            Backend::Claude => "Claude",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Settings {
    pub chat_backend: Backend,
    /// Command used for opencode (name on PATH or absolute path).
    pub opencode_cmd: String,
    /// Command used for Claude Code (name on PATH or absolute path).
    pub claude_cmd: String,
    /// Optional model for opencode, e.g. "provider/model"; empty = opencode's default.
    pub opencode_model: String,
    /// Optional model for Claude Code; empty = its default.
    pub claude_model: String,
    /// Last outer position of the dashboard window (picks the monitor on start).
    pub dashboard_pos: Option<[f32; 2]>,
    pub dashboard_size: Option<[f32; 2]>,
    /// Open fullscreen (F11). Off by default: the dashboard is a normal window.
    pub fullscreen: bool,
    /// The window was maximised when last closed.
    pub maximized: bool,
    pub zoom: f32,
    pub show_done_followups: bool,
    /// Google News edition ("BE:nl"); empty = news off.
    pub news_edition: String,
    /// Town or city for the weather; empty = not set.
    pub weather_city: String,
    /// Latitude and longitude of the town picked from the search list; None = look the
    /// typed name up.
    pub weather_at: Option<(f64, f64)>,
    /// What is behind the cards.
    pub background: crate::sky::Background,
    /// Freeze the moving sky while the graphics card is busy with something else.
    pub auto_freeze: bool,
    /// Streamer mode: the plugin card is left out completely until this is off again.
    pub streamer_mode: bool,
    /// The locked parts (photo safe, sealed documents, the plugin) lock after this many minutes
    /// without use.
    pub vault_lock_minutes: u32,
    /// How see-through the sticky notes are: 1.0 = solid, 0.3 = mostly see-through.
    /// The text always stays solid.
    pub note_opacity: f32,
    /// Sticky notes are on: off hides their buttons and `tempus note(s)` opens none
    /// (for desktops that show their notes with another app).
    pub sticky_notes: bool,
    /// Cards with a password of their own (Settings → Card locks).
    pub locks: Vec<crate::cardlock::CardLock>,
    /// The Trades card (BTC price + portfolio) is on the dashboard.
    pub trades_card: bool,
    /// Fee of a market sell on the user's exchange, in percent: used for "worth after the fee".
    pub sell_fee_pct: f32,
    /// A quiet chime when a price alert fires.
    pub alert_sound: bool,
    /// Its loudness, 0..1 (0.25 = a quarter of full volume).
    pub alert_volume: f32,
    /// Output for the chime; empty = the first analog sound card.
    pub alert_sink: String,
    /// Keys this build does not know (written by a newer one): kept and written back,
    /// so going back to an older build and forward again loses nothing.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Settings {
    pub fn chime(&self) -> crate::trades::Chime {
        crate::trades::Chime {
            on: self.alert_sound,
            volume: self.alert_volume,
            sink: self.alert_sink.clone(),
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            chat_backend: Backend::OpenCode,
            opencode_cmd: "opencode".into(),
            claude_cmd: "claude".into(),
            opencode_model: String::new(),
            claude_model: String::new(),
            dashboard_pos: None,
            dashboard_size: None,
            fullscreen: false,
            maximized: false,
            zoom: 1.0,
            show_done_followups: false,
            news_edition: "BE:nl".into(),
            weather_city: String::new(),
            weather_at: None,
            background: crate::sky::Background::default(),
            auto_freeze: true,
            streamer_mode: false,
            vault_lock_minutes: 5,
            note_opacity: 1.0,
            sticky_notes: sticky_notes_default(),
            locks: Vec::new(),
            trades_card: true,
            sell_fee_pct: crate::trades::DEFAULT_FEE_PCT,
            alert_sound: true,
            alert_volume: 0.25,
            alert_sink: String::new(),
            extra: serde_json::Map::new(),
        }
    }
}

/// Lowest note opacity: below this a note gets hard to find on a busy desktop.
pub const NOTE_OPACITY_MIN: f32 = 0.3;

pub fn clamp_note_opacity(v: f32) -> f32 {
    if v.is_finite() { v.clamp(NOTE_OPACITY_MIN, 1.0) } else { 1.0 }
}

/// Note opacity from planner.json, for the note processes. Read-only and quiet:
/// a note must never move or rewrite the dashboard's file, so errors just give `None`.
pub fn read_note_opacity() -> Option<f32> {
    #[derive(Deserialize)]
    struct Part {
        settings: PartSettings,
    }
    #[derive(Deserialize)]
    struct PartSettings {
        note_opacity: f32,
    }
    // lint-allow(swallowed-error): no settings file yet or unreadable: the default applies
    let bytes = read_file(&tempus_file()).ok()?;
    let p: Part = serde_json::from_slice(&bytes).ok()?;
    Some(clamp_note_opacity(p.settings.note_opacity))
}

/// Sticky notes when planner.json does not say: on, unless built with
/// `TEMPUS_STICKY_NOTES=off` (a build for a desktop whose notes come from elsewhere).
fn sticky_notes_default() -> bool {
    option_env!("TEMPUS_STICKY_NOTES") != Some("off")
}

/// Sticky notes on or off, from planner.json, for `tempus note(s)`. Read-only like
/// [`read_note_opacity`]; an unreadable file or a missing key gives the build default.
pub fn read_sticky_notes() -> bool {
    #[derive(Deserialize)]
    struct Part {
        settings: PartSettings,
    }
    #[derive(Deserialize)]
    struct PartSettings {
        #[serde(default = "sticky_notes_default")]
        sticky_notes: bool,
    }
    read_file(&tempus_file())
        .ok()
        .and_then(|b| serde_json::from_slice::<Part>(&b).ok())
        // lint-allow(result-to-default): no settings file yet or unreadable: the default applies
        .map_or(sticky_notes_default(), |p| p.settings.sticky_notes)
}

/// Entry and follow-up ids stay at or below this (2^53, exact in any JSON reader).
const MAX_ID: u64 = 1 << 53;

impl TempusData {
    pub const VERSION: u32 = 1;

    pub fn load() -> Self {
        SETTINGS_DROPPED.set(false);
        let mut d: Self = load_json(&tempus_file());
        // a value left out, or a file a newer build wrote (it may mean more than this
        // build can tell): keep the file as it was. Not when the file was set aside as
        // damaged after an item was dropped: nothing is left there to keep, and a copy
        // that cannot be made would block every save of the session
        let dropped = SETTINGS_DROPPED.replace(false);
        if (dropped || d.version > Self::VERSION) && tempus_file().exists() {
            keep_copy(&tempus_file());
        }
        d.version = Self::VERSION;
        d.fix_ids();
        // a hand-edited 100 would make the break-even price "€ inf"
        if !(0.0..=10.0).contains(&d.settings.sell_fee_pct) {
            d.settings.sell_fee_pct = crate::trades::DEFAULT_FEE_PCT;
        }
        // a hand-edited 1e9 or 0.0001 would make the window gigantic or microscopic.
        // egui's own range (Ctrl +/- go from 0.2 to 5.0), so a zoom set from the keys
        // stays: the saved window size and spot are in zoomed points
        if !(0.2..=5.0).contains(&d.settings.zoom) {
            d.settings.zoom = 1.0;
        }
        // the Settings field takes 1 to 240; a hand-edited 0 locked the photo safe,
        // the sealed documents and the plugin again in every frame
        d.settings.vault_lock_minutes = d.settings.vault_lock_minutes.clamp(1, 240);
        // a hand-edited 1e30 or a negative size went straight to the window system: a
        // window size or spot that makes no sense is forgotten (the default is used)
        d.settings.dashboard_size = d.settings.dashboard_size.filter(|s| s.iter().all(|v| v.is_finite() && (300.0..=20_000.0).contains(v)));
        d.settings.dashboard_pos = d.settings.dashboard_pos.filter(|p| p.iter().all(|v| v.is_finite() && v.abs() <= 100_000.0));
        d
    }

    /// Save only when the data differs from the last save made here (`last` holds its
    /// hash). A save of the chat, trades or layout alone then leaves planner.json as it
    /// is: no encrypt + sync for nothing, and the open notes need not re-read it.
    pub fn save_if_changed(&self, last: &mut Option<[u8; 32]>) -> io::Result<()> {
        use sha2::Digest as _;
        if COPY_FAILED.load(std::sync::atomic::Ordering::Relaxed) {
            let path = tempus_file();
            if !try_keep_copy(&path) {
                return Err(io::Error::other(
                    "not saved: a copy of the settings a newer version wrote could not be made",
                ));
            }
            COPY_FAILED.store(false, std::sync::atomic::Ordering::Relaxed);
        }
        let bytes = to_json_private(self)?;
        let hash: [u8; 32] = sha2::Sha256::digest(&bytes[..]).into();
        if *last == Some(hash) {
            return Ok(());
        }
        let path = tempus_file();
        write_atomic(&path, &crate::crypt::seal_file(&label_of(&path), &bytes)?)?;
        *last = Some(hash);
        Ok(())
    }

    /// Every entry and follow-up its own id (they share one id space: one without an
    /// id, or with another's, gets a new one), and a counter above them all.
    fn fix_ids(&mut self) {
        let max_id = self
            .entries
            .iter()
            .map(|e| e.id)
            .chain(self.followups.iter().map(|f| f.id))
            .filter(|&id| id <= MAX_ID)
            .max()
            .unwrap_or(0);
        // a hand-edited id near u64::MAX made every later id the same (saturating_add):
        // such ids are renumbered as clashes, and the counter starts below them
        if self.next_id > MAX_ID {
            self.next_id = 0;
        }
        self.next_id = self.next_id.max(max_id + 1);
        self.renumber_clashes();
    }

    fn renumber_clashes(&mut self) {
        // (ids above MAX_ID count as clashes: see `fix_ids`)
        let mut seen = std::collections::HashSet::new();
        let mut clash = Vec::new();
        for (i, e) in self.entries.iter().enumerate() {
            if e.id == 0 || e.id > MAX_ID || !seen.insert(e.id) {
                clash.push((true, i));
            }
        }
        for (i, f) in self.followups.iter().enumerate() {
            if f.id == 0 || f.id > MAX_ID || !seen.insert(f.id) {
                clash.push((false, i));
            }
        }
        for (entry, i) in clash {
            let id = self.new_id();
            if entry {
                self.entries[i].id = id;
            } else {
                self.followups[i].id = id;
            }
        }
    }

    pub fn new_id(&mut self) -> u64 {
        let id = self.next_id.max(1);
        self.next_id = id.saturating_add(1);
        id
    }
}

// ---------------------------------------------------------------- repeats

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepeatUnit {
    Once,
    Days,
    Weeks,
    Months,
}

impl RepeatUnit {
    pub const ALL: [RepeatUnit; 4] = [Self::Once, Self::Days, Self::Weeks, Self::Months];
    pub fn label(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Days => "every N days",
            Self::Weeks => "every N weeks",
            Self::Months => "every N months",
        }
    }
}

/// The dates of a repeating plan: `count` dates starting at `start`, `every` units apart.
/// Monthly repeats keep the start day where possible (31 Jan -> 28/29 Feb -> 31 Mar).
pub fn repeat_dates(start: NaiveDate, unit: RepeatUnit, every: u32, count: u32) -> Vec<NaiveDate> {
    let every = every.max(1);
    let count = if unit == RepeatUnit::Once {
        1
    } else {
        count.clamp(1, 500)
    };
    (0..count)
        .filter_map(|i| {
            // (a checked product: a huge `every` overflowed, and a panic in release builds)
            let n = i.checked_mul(every)?;
            match unit {
                RepeatUnit::Once => Some(start),
                RepeatUnit::Days => start.checked_add_days(chrono::Days::new(n as u64)),
                RepeatUnit::Weeks => start.checked_add_days(chrono::Days::new(u64::from(n) * 7)),
                RepeatUnit::Months => start.checked_add_months(Months::new(n)),
            }
        })
        .collect()
}

/// Parse a date typed by the user: 2026-11-26, 26-11-2026, 26/11/2026, 26.11.2026.
/// A two-digit year means 20xx up to 69 and 19xx from 70 ("26/11/26" is 2026, "01/01/99"
/// is 1999); a year of 3 digits or of 1 is refused (chrono alone reads "26/11/26" as the
/// year 26). A trailing dot or comma ("26.11.2026.", as
/// written in Belgium), an en or em dash and spaces between the parts are taken too.
pub fn parse_date(s: &str) -> Option<NaiveDate> {
    let s = s.trim().trim_end_matches(['.', ',']).trim_end();
    let parts: Vec<&str> = s.split(['-', '–', '—', '/', '.', ' ']).filter(|p| !p.is_empty()).collect();
    if parts.len() != 3 || !parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let year = |y: &str| match y.len() {
        // year 0000 is no real year (and the calendar views start at year 1)
        4 => y.parse::<i32>().ok().filter(|&y| y >= 1),
        2 => y.parse::<i32>().ok().map(|y| if y >= 70 { 1900 + y } else { 2000 + y }),
        _ => None,
    };
    let num = |x: &str| (x.len() <= 2).then(|| x.parse::<u32>().ok()).flatten();
    let (y, m, d) = if parts[0].len() == 4 {
        (year(parts[0])?, num(parts[1])?, num(parts[2])?)
    } else {
        (year(parts[2])?, num(parts[1])?, num(parts[0])?)
    };
    NaiveDate::from_ymd_opt(y, m, d)
}

// ---------------------------------------------------------------- sticky notes

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Note {
    pub id: String,
    pub text: String,
    pub color: usize,
    /// Outer window position in desktop coordinates (X11 / XWayland).
    pub pos: Option<[f32; 2]>,
    pub size: [f32; 2],
    pub on_top: bool,
    pub all_workspaces: bool,
    /// The workspace of a note that is not on all of them (_NET_WM_DESKTOP), so it
    /// comes back there: it opened on the current workspace after every login.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<u32>,
    /// Hidden notes are kept on disk but not opened by `tempus notes`.
    pub hidden: bool,
    /// In the group (Ctrl+click): Ctrl+drag on one grouped note moves them all.
    pub grouped: bool,
    /// Keys a newer build wrote: kept and written back (each note process rewrites
    /// its file, so an older build would drop them).
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for Note {
    fn default() -> Self {
        Self {
            id: String::new(),
            text: String::new(),
            color: 0,
            pos: None,
            size: [260.0, 240.0],
            on_top: true,
            all_workspaces: true,
            workspace: None,
            hidden: false,
            grouped: false,
            extra: Default::default(),
        }
    }
}

pub fn note_path(id: &str) -> PathBuf {
    notes_dir().join(format!("{id}.json"))
}

/// A note id must be a plain file stem (no path tricks from the command line).
pub fn valid_note_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn list_notes() -> Vec<Note> {
    let Ok(rd) = fs::read_dir(notes_dir()) else {
        return Vec::new();
    };
    let mut out: Vec<Note> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            (p.extension()? == "json").then_some(())?;
            let id = p.file_stem()?.to_str()?.to_owned();
            valid_note_id(&id).then_some(())?;
            // an unreadable note is left out of the list (and left where it is), not
            // replaced by an empty one that its process would then save over it
            let bytes = read_file(&p)
                .inspect_err(|e| eprintln!("tempus: cannot read {} ({e})", p.display()))
                // lint-allow(swallowed-error): the error is logged by inspect_err just above
                .ok()?;
            let mut n: Note = serde_json::from_slice(&bytes)
                .inspect_err(|e| eprintln!("tempus: cannot read {} ({e})", p.display()))
                .ok()?;
            n.id = id;
            Some(n)
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_of_the_last_frame_is_no_use_while_minimised() {
        let ctx = egui::Context::default();
        let click = egui::RawInput {
            events: vec![egui::Event::PointerButton {
                pos: egui::pos2(5.0, 5.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
            ..Default::default()
        };
        let mut used = Vec::new();
        // a full frame with the click on Minimise: that is use
        ctx.run_ui(click, |ui| used.push(used_now(ui.ctx(), "t"))).textures_delta.clear();
        // then only `logic` runs; the old click is still in the input
        for _ in 0..3 {
            let _ = ctx.run_logic(&egui::RawInput::default(), |c| used.push(used_now(c, "t")));
        }
        assert!(used[0], "the click counts");
        assert!(!used[2] && !used[3], "no new pass, no new use: {used:?}");
        // back on screen with a key press: use again
        let key = egui::RawInput {
            events: vec![egui::Event::Text("a".into())],
            ..Default::default()
        };
        let mut again = false;
        ctx.run_ui(key, |ui| again = used_now(ui.ctx(), "t")).textures_delta.clear();
        assert!(again);
    }

    #[test]
    fn keys_of_a_newer_build_are_written_back() {
        let json = r#"{"version":1,"later_list":[1,2],"settings":{"zoom":1.0,"later_option":"x"},
            "entries":[{"id":1,"date":"2026-11-29","title":"t","later_flag":true}],
            "followups":[{"id":2,"title":"f","later_note":"n"}]}"#;
        let d: TempusData = serde_json::from_str(json).unwrap();
        let back = serde_json::to_value(&d).unwrap();
        assert_eq!(back["later_list"], serde_json::json!([1, 2]));
        assert_eq!(back["settings"]["later_option"], "x");
        assert_eq!(back["entries"][0]["later_flag"], true);
        assert_eq!(back["followups"][0]["later_note"], "n");
        assert_eq!(d.entries[0].title, "t");
    }

    #[test]
    fn year_zero_is_no_date() {
        assert_eq!(parse_date("0000-05-01"), None);
        assert!(parse_date("0001-05-01").is_some());
    }

    #[test]
    fn damaged_copies_are_never_overwritten() {
        let dir = std::env::temp_dir().join(format!("tempus-aside-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x.json");
        for body in [b"one".as_slice(), b"two"] {
            std::fs::write(&p, body).unwrap();
            keep_aside(&p, "test").unwrap();
        }
        let mut kept: Vec<Vec<u8>> =
            std::fs::read_dir(&dir).unwrap().map(|e| std::fs::read(e.unwrap().path()).unwrap()).collect();
        kept.sort();
        assert_eq!(kept, [b"one".to_vec(), b"two".to_vec()]);
        // nothing to move: an error, so the caller does not go on with a default
        assert!(keep_aside(&p, "gone").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_folder_that_is_not_ours_is_recognised() {
        let dir = std::env::temp_dir().join(format!("tempus-foreign-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // empty: a new data folder
        assert!(!has_foreign_content(&dir));
        // somebody else's files only
        std::fs::write(dir.join("report.pdf"), b"x").unwrap();
        assert!(has_foreign_content(&dir));
        // one of ours in it: it is a data folder
        std::fs::write(dir.join("planner.json"), b"{}").unwrap();
        assert!(!has_foreign_content(&dir));
        // a folder that is not there is not foreign (it gets made)
        assert!(!has_foreign_content(&dir.join("nope")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stale_temp_files_are_recognised() {
        let dir = std::env::temp_dir().join(format!("tempus-tmpsweep-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("index.bin.4000000.7.tmp"); // a pid that is not running
        let keep = dir.join("notes.txt");
        std::fs::write(&old, b"x").unwrap();
        std::fs::write(&keep, b"x").unwrap();
        let young = dir.join("a.json.4000000.8.tmp");
        std::fs::write(&young, b"x").unwrap();
        let mine = dir.join(format!("b.json.{}.1.tmp", std::process::id()));
        std::fs::write(&mine, b"x").unwrap();
        for p in [&old, &keep, &mine] {
            let f = std::fs::File::options().write(true).open(p).unwrap();
            f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600)).unwrap();
        }
        assert_eq!(sweep_stale_tmp_in(&dir), 1);
        assert!(!old.exists());
        // a file that is not a temp file, a young one, one of this process: all stay
        assert!(keep.exists() && young.exists() && mine.exists());
        // the chat programs' folder is theirs: a dated .tmp of theirs stays
        let chat = dir.join("chat-workdir");
        std::fs::create_dir_all(&chat).unwrap();
        let theirs = chat.join("report.4000001.tmp");
        std::fs::write(&theirs, b"x").unwrap();
        let f = std::fs::File::options().write(true).open(&theirs).unwrap();
        f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600)).unwrap();
        assert_eq!(sweep_stale_tmp_in(&dir), 0);
        assert!(theirs.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn one_bad_entry_does_not_reset_the_tempus() {
        let json = r#"{"entries":[{"id":1,"date":"2026-12-01","title":"ok"},
            {"id":2,"date":"2026-02-30","title":"bad date"},{"id":3,"date":"2026-12-03","title":"also ok"}],
            "followups":[{"id":-1}]}"#;
        let d: TempusData = serde_json::from_str(json).unwrap();
        assert_eq!(d.entries.len(), 2);
        assert_eq!(d.entries[1].title, "also ok");
        assert!(d.followups.is_empty());
        assert!(SETTINGS_DROPPED.replace(false));
    }

    #[test]
    fn a_word_that_starts_with_am_is_no_meridiem() {
        assert_eq!(time_key("12:00 Amy").1, 12 * 60);
        assert_eq!(time_key("12:30 Amsterdam trip").1, 12 * 60 + 30);
        assert_eq!(time_key("12:00 am.").1, 0);
        assert_eq!(time_key("3 PM").1, 15 * 60);
        // with dots: "p.m." is the afternoon too
        assert_eq!(time_key("9:00 p.m.").1, 21 * 60);
        assert_eq!(time_key("9:00 P.M. dinner").1, 21 * 60);
        assert_eq!(time_key("12:15 a.m.").1, 15);
        assert_eq!(time_key("9:00 p.mail").1, 9 * 60);
    }

    #[test]
    fn a_null_list_is_an_empty_one() {
        let d: TempusData = serde_json::from_str(r#"{"entries":null,"followups":null}"#).unwrap();
        assert!(d.entries.is_empty() && d.followups.is_empty());
        SETTINGS_DROPPED.set(false);
    }

    #[test]
    fn no_copy_is_needed_of_a_file_that_is_gone() {
        let dir = std::env::temp_dir().join(format!("tempus-gone-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(try_keep_copy(&dir.join("planner.json")));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn newer_keys_of_notes_and_planned_dates_survive() {
        let n: Note = serde_json::from_str(r#"{"id":"a","future":{"x":1}}"#).unwrap();
        assert!(serde_json::to_string(&n).unwrap().contains("future"));
        let p: Planned = serde_json::from_str(r#"{"date":"2026-12-01","future":2}"#).unwrap();
        assert!(serde_json::to_string(&p).unwrap().contains("future"));
    }

    #[test]
    fn entry_times_sort_by_clock() {
        let mut v = vec!["14:30", "9:00", "", "lunch", "10u30", "9.15", "8", "23:59", "Avond", "07:05-08:00", "25:00"];
        v.sort_by_cached_key(|t| time_key(t));
        assert_eq!(
            v,
            vec!["", "07:05-08:00", "8", "9:00", "9.15", "10u30", "14:30", "23:59", "25:00", "Avond", "lunch"]
        );
        assert_eq!(time_key("9h"), (1, 540, "9h".into()));
        assert_eq!(time_key("é"), (2, 0, "é".into()));
        assert_eq!(time_key("123"), (2, 0, "123".into()));
        // the 12-hour clock
        assert_eq!(time_key("2:30pm").1, 14 * 60 + 30);
        assert_eq!(time_key("12:15 AM").1, 15);
        assert_eq!(time_key("12pm").1, 12 * 60);
        assert_eq!(time_key("9 am").1, 9 * 60);
    }

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn a_huge_interval_does_not_overflow() {
        let d0 = d(2026, 1, 1);
        // (u32::MAX * 3 overflowed: a panic with overflow checks on)
        assert!(repeat_dates(d0, RepeatUnit::Days, u32::MAX, 500).len() <= 1);
        assert!(repeat_dates(d0, RepeatUnit::Weeks, u32::MAX, 500).len() <= 1);
        assert!(repeat_dates(d0, RepeatUnit::Months, u32::MAX, 500).len() <= 1);
        assert_eq!(repeat_dates(d0, RepeatUnit::Days, 1, 3).len(), 3);
    }

    #[test]
    fn repeat_weeks() {
        let v = repeat_dates(d(2026, 11, 26), RepeatUnit::Weeks, 2, 3);
        assert_eq!(v, vec![d(2026, 11, 26), d(2026, 12, 10), d(2026, 12, 24)]);
    }

    #[test]
    fn repeat_months_clamps_day() {
        let v = repeat_dates(d(2027, 1, 31), RepeatUnit::Months, 1, 3);
        assert_eq!(v, vec![d(2027, 1, 31), d(2027, 2, 28), d(2027, 3, 31)]);
    }

    #[test]
    fn entries_without_an_id_or_with_the_same_one_get_their_own() {
        let mut d: TempusData = serde_json::from_str(
            r#"{"next_id":0,"entries":[{"date":"2026-12-01","title":"a"},{"date":"2026-12-02","title":"b"},{"id":7,"date":"2026-12-03","title":"c"},{"id":7,"date":"2026-12-04","title":"d"}]}"#,
        )
        .unwrap();
        d.next_id = 8;
        d.renumber_clashes();
        let ids: Vec<u64> = d.entries.iter().map(|e| e.id).collect();
        assert_eq!(ids[2], 7, "the first holder keeps its id");
        let set: std::collections::HashSet<u64> = ids.iter().copied().collect();
        assert_eq!(set.len(), 4, "{ids:?}");
        assert!(!ids.contains(&0));
    }

    #[test]
    fn a_kept_copy_is_labelled_as_its_original() {
        let d = data_dir();
        assert_eq!(label_of_original(&d.join("planner.json.newer-20261130-120000")), "planner.json");
        assert_eq!(label_of_original(&d.join("notes/7.json.damaged-20261130-120000")), "notes/7.json");
        assert_eq!(label_of_original(&d.join("planner.json")), "planner.json");
    }

    #[test]
    fn an_id_near_the_top_is_renumbered_and_new_ids_differ() {
        let mut d: TempusData = serde_json::from_str(
            r#"{"next_id":18446744073709551615,"entries":[{"id":18446744073709551615,"date":"2026-12-01","title":"a"},{"id":5,"date":"2026-12-02","title":"b"}]}"#,
        )
        .unwrap();
        d.fix_ids();
        assert_eq!(d.entries[1].id, 5);
        assert_eq!(d.entries[0].id, 6);
        let (x, y) = (d.new_id(), d.new_id());
        assert!(x != y && x > 6 && y <= MAX_ID, "{x} {y}");
    }

    #[test]
    fn once_ignores_count() {
        assert_eq!(repeat_dates(d(2026, 1, 1), RepeatUnit::Once, 5, 9).len(), 1);
    }

    #[test]
    fn parse_formats() {
        for s in ["2026-11-26", "26-11-2026", "26/11/2026", " 26.11.2026 "] {
            assert_eq!(parse_date(s), Some(d(2026, 11, 26)), "{s}");
        }
        assert_eq!(parse_date("tomorrow"), None);
        // as written in Belgium, pasted from a letter or a table
        assert_eq!(parse_date("26.11.2026."), Some(d(2026, 11, 26)));
        assert_eq!(parse_date("26–11–2026"), Some(d(2026, 11, 26)));
        assert_eq!(parse_date("26 11 2026"), Some(d(2026, 11, 26)));
        assert_eq!(parse_date("01/01/99"), Some(d(1999, 1, 1)));
        assert_eq!(parse_date("01/01/69"), Some(d(2069, 1, 1)));
        assert_eq!(parse_date("26/11/"), None);
        assert_eq!(parse_date("26/11/26"), Some(d(2026, 11, 26)));
        assert_eq!(parse_date("2026/11/26"), Some(d(2026, 11, 26)));
        assert_eq!(parse_date("05-12-026"), None);
        assert_eq!(parse_date("31/02/2026"), None);
    }

    #[test]
    fn unknown_setting_costs_that_setting_only() {
        let lock = |card: &str| {
            format!(r#"{{"card":"{card}","m_kib":19456,"t":2,"p":1,"salt":"s","hash":"h"}}"#)
        };
        let json = format!(
            r#"{{"version":1,"next_id":5,"entries":[{{"id":3,"date":"2026-11-28","title":"keep me"}}],
            "settings":{{"chat_backend":"Gemini","zoom":null,"weather_city":"Gent",
            "locks":[{},{}]}}}}"#,
            lock("Timer"),
            lock("Headlines")
        );
        let d: TempusData = serde_json::from_str(&json).expect("loads");
        assert_eq!(d.entries.len(), 1);
        assert_eq!(d.entries[0].title, "keep me");
        assert_eq!(d.settings.weather_city, "Gent");
        assert_eq!(d.settings.chat_backend, Backend::OpenCode);
        assert_eq!(d.settings.zoom, 1.0);
        assert_eq!(d.settings.locks.len(), 1);
        assert_eq!(d.settings.locks[0].card, crate::layout::Card::Timer);
        assert!(SETTINGS_DROPPED.replace(false));
    }

    /// Test-shell helper: seal the plain JSON file `$TEMPUS_SEAL_PLAIN` as planner.json
    /// of `$TEMPUS_DATA_DIR` (key from `TEMPUS_KEY_HEX`; the folder needs its keycheck):
    /// `cargo test -- --ignored seal_plain_tempus_json`
    #[test]
    #[ignore]
    fn seal_plain_tempus_json() {
        let plain = fs::read(std::env::var("TEMPUS_SEAL_PLAIN").expect("TEMPUS_SEAL_PLAIN")).unwrap();
        crate::crypt::init_existing().expect("test key");
        let path = tempus_file();
        write_atomic(&path, &crate::crypt::seal_file(&label_of(&path), &plain).unwrap()).unwrap();
    }

    #[test]
    fn note_ids() {
        assert!(valid_note_id("a1b2-c3"));
        assert!(!valid_note_id("../x"));
        assert!(!valid_note_id(""));
    }

    #[test]
    fn atomic_roundtrip_and_damaged_file() {
        let dir = std::env::temp_dir().join(format!("tempus-test-{}", uuid::Uuid::new_v4()));
        let p = dir.join("x.json");
        let mut data = TempusData::default();
        data.entries.push(Entry {
            id: 3,
            title: "plain-title-marker".into(),
            ..Default::default()
        });
        crate::crypt::set_test_key();
        save_json(&p, &data).unwrap();
        let raw = fs::read(&p).unwrap();
        assert!(crate::crypt::is_encrypted(&raw) && !raw.windows(18).any(|w| w == b"plain-title-marker"));
        let back: TempusData = load_json(&p);
        assert_eq!(back.entries[0].title, "plain-title-marker");
        // the set-aside copies, counted and cleared after every step: one left over from
        // an earlier step made the later "kept aside" checks true without proving anything
        let damaged = |dir: &Path| {
            fs::read_dir(dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains(".damaged-")).count()
        };
        let clear = |dir: &Path| {
            for e in fs::read_dir(dir).unwrap().flatten() {
                if e.file_name().to_string_lossy().contains(".damaged-") {
                    fs::remove_file(e.path()).unwrap();
                }
            }
        };
        assert_eq!(damaged(&dir), 0);
        // a plain file (not written by Tempus) is refused and kept aside
        fs::write(&p, serde_json::to_vec(&data).unwrap()).unwrap();
        let plain: TempusData = load_json(&p);
        assert!(plain.entries.is_empty());
        assert_eq!(damaged(&dir), 1, "the plain file must be kept aside");
        clear(&dir);
        // another file's sealed copy (swapped in) does not open under this name
        save_json(&dir.join("other.json"), &data).unwrap();
        fs::copy(dir.join("other.json"), &p).unwrap();
        let swapped: TempusData = load_json(&p);
        assert!(swapped.entries.is_empty(), "a file bound to another name must not open");
        assert_eq!(damaged(&dir), 1, "the swapped file must be kept aside");
        clear(&dir);
        // a sealed file that does not open is kept aside, like bad JSON
        let mut bad = crate::crypt::seal_file(&label_of(&p), b"{}").unwrap();
        *bad.last_mut().unwrap() ^= 1;
        fs::write(&p, &bad).unwrap();
        let _: TempusData = load_json(&p);
        assert_eq!(damaged(&dir), 1, "the tampered file must be kept aside");
        clear(&dir);
        save_json(&p, &data).unwrap();
        fs::write(&p, b"{ not json").unwrap();
        let fresh: TempusData = load_json(&p);
        assert!(fresh.entries.is_empty());
        assert_eq!(damaged(&dir), 1, "damaged file must be kept aside");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn private_keeps_owner_bits_and_skips_the_chat_folder() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777;
        let set = |p: &Path, m: u32| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
        let dir = std::env::temp_dir().join(format!("tempus-private-{}", uuid::Uuid::new_v4()));
        let chat = dir.join("chat-workdir");
        fs::create_dir_all(chat.join("hooks")).unwrap();
        fs::create_dir_all(dir.join("notes")).unwrap();
        let data = dir.join("planner.json");
        let script = dir.join("notes/run.sh");
        let hook = chat.join("hooks/pre-commit");
        for p in [&data, &script, &hook] {
            fs::write(p, b"x").unwrap();
        }
        set(&data, 0o664);
        set(&script, 0o775);
        set(&hook, 0o755);
        set(&dir.join("notes"), 0o775);
        set(&chat, 0o775);
        set(&chat.join("hooks"), 0o775);
        // an outside file reached by a link must stay as it is
        let outside = std::env::temp_dir().join(format!("tempus-outside-{}", uuid::Uuid::new_v4()));
        fs::write(&outside, b"x").unwrap();
        set(&outside, 0o644);
        std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();
        make_private(&dir, &chat);
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&data), 0o600);
        assert_eq!(mode(&script), 0o700, "the owner keeps the execute bit");
        assert_eq!(mode(&dir.join("notes")), 0o700);
        assert_eq!(mode(&chat), 0o700, "the chat folder itself is closed");
        assert_eq!(mode(&chat.join("hooks")), 0o775, "but not gone into");
        assert_eq!(mode(&hook), 0o755);
        assert_eq!(mode(&outside), 0o644);
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_file(&outside).unwrap();
    }

    #[test]
    fn private_json_needs_no_growing() {
        let data = vec!["some text \"quoted\" é".to_owned(); 500];
        let buf = to_json_private(&data).unwrap();
        assert_eq!(buf.as_slice(), serde_json::to_vec(&data).unwrap().as_slice());
        assert_eq!(buf.capacity(), buf.len() + 64, "sized up front, never grown");
    }
}
