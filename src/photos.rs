// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! The photo safe: pictures and videos kept encrypted in `photos/`, behind a password of
//! their own.
//!
//! `safe.json` holds the Argon2id settings and a random master key, wrapped with the key
//! from the password (so a new password only rewrites that file). With the master key:
//! `index.bin` (names, albums, sizes, which ones are videos), `<id>.img` (the original
//! file, picture or video, byte for byte) and `<id>.thumb` (a small JPEG for the grid),
//! each XChaCha20-Poly1305 and bound to its own name (one cannot be swapped for another).
//! `.img` and `.thumb` files are sealed streams ([`crate::stream`]): read in pieces (a
//! video plays while it stays encrypted on disk) and padded, so their size on disk does
//! not give away the exact size of the original. Files of older Tempus versions (one sealed
//! block, unpadded) still open.
//! Nothing is decrypted to disk; a video plays through [`crate::videoplay`] (decrypted
//! in memory as the player reads it), and files only leave the safe through Export.
//!
//! There is no way to get the photos back if the password is forgotten.

#![forbid(unsafe_code)]

use crate::crypt::{is_v1, open_bound, open_named, open_with, seal_named};
use crate::store;
use crate::stream;
use crate::theme;
use crate::videoplay;
use crate::secure::{self, Header, Kdf, DEFAULT_KDF, MIN_PASSWORD};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use eframe::egui::{self, Key as EKey, RichText, TextureHandle};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;
use zeroize::{Zeroize, Zeroizing};

const FORMAT: &str = "planner-photos-1";
const THUMB: u32 = 320;
/// Longest side of the picture shown in the viewer (graphics cards have a texture limit).
const VIEW_MAX: u32 = 4096;
const MAX_FILE: u64 = 300 * 1024 * 1024;
/// Thumbnails decoded per frame, so a big album does not freeze the window.
const THUMBS_PER_FRAME: usize = 8;
/// Thumbnail textures kept (about 0.3 MB each): past this, only the ones on screen stay.
const THUMBS_KEEP: usize = 300;
const EXTENSIONS: [&str; 6] = ["jpg", "jpeg", "png", "webp", "gif", "bmp"];
const VIDEO_EXTENSIONS: [&str; 11] = ["mp4", "m4v", "mov", "mkv", "webm", "avi", "3gp", "mpg", "mpeg", "wmv", "flv"];
/// Biggest video taken in (it is sealed in pieces, so memory is no limit; the disk is).
const MAX_VIDEO: u64 = 64 << 30;
/// ffprobe / ffmpeg get this long per video before they are stopped.
const TOOL_SECS: u64 = 60;

/// Shared, not copied: a key moved into a thread or a channel would leave its bytes in
/// memory freed unwiped; one heap copy is wiped when the last holder goes.
type MasterKey = std::sync::Arc<Zeroizing<[u8; 32]>>;

pub fn dir() -> PathBuf {
    store::data_dir().join("photos")
}
fn header_path(d: &Path) -> PathBuf {
    d.join("safe.json")
}
fn index_path(d: &Path) -> PathBuf {
    d.join("index.bin")
}
fn img_path(d: &Path, id: u64) -> PathBuf {
    d.join(format!("{id}.img"))
}
fn thumb_path(d: &Path, id: u64) -> PathBuf {
    d.join(format!("{id}.thumb"))
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Photo {
    pub id: u64,
    pub name: String,
    pub album: String,
    /// When it went into the safe (Unix seconds).
    pub added: i64,
    pub w: u32,
    pub h: u32,
    pub bytes: u64,
    /// A video (played in mpv or VLC), not a picture.
    pub video: bool,
    /// A video's length in seconds (0 = not known).
    pub secs: u32,
}

#[derive(Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct Index {
    pub next_id: u64,
    pub photos: Vec<Photo>,
    /// Every file of the safe is in the name-bound format: the old one is refused
    /// (known from the wrapped key, see [`write_header`]; not stored in the list).
    #[serde(skip)]
    pub bound: bool,
}

/// What the wrapped key in `safe.json` is sealed to once the safe is converted: the
/// password itself vouches for "all files bound", a hand-edited header cannot undo it.
const HEADER_LABEL: &str = "photos/safe.json";

// ------------------------------------------------------------------ storage

fn kdf_ok(h: &Header) -> bool {
    Kdf { m_kib: h.m_kib, t: h.t, p: h.p }.within_limits()
}

/// `bound`: every file of the safe is in the name-bound format (the key is then
/// wrapped bound too, and old-format files are refused from then on).
fn write_header(d: &Path, pw: &str, master: &[u8; 32], kdf: Kdf, bound: bool) -> io::Result<()> {
    secure::write_header(&header_path(d), FORMAT, HEADER_LABEL, pw, master, kdf, bound)
}

pub fn create(d: &Path, pw: &str, kdf: Kdf) -> io::Result<(MasterKey, Index)> {
    if header_path(d).exists() {
        return Err(io::Error::other("a photo safe already exists"));
    }
    // the header is gone but the pictures are not: a new safe would overwrite them
    if index_path(d).exists() || highest_id_on_disk(d) > 0 {
        return Err(io::Error::other(
            "photos are still there without their safe.json: restore that file from a backup first",
        ));
    }
    std::fs::create_dir_all(d)?;
    let master = MasterKey::new(Zeroizing::new(secure::random::<32>()?));
    let index = Index { next_id: 1, photos: Vec::new(), bound: true };
    // the header first: an index.bin written before it is under a key nobody has if
    // Tempus is stopped in between (the key derivation takes a second), and every
    // later try was refused as "photos without their safe.json". No index.bin opens as
    // an empty safe, so one that cannot be written now is no harm.
    write_header(d, pw, &master, kdf, /* bound = */ true)?;
    if let Err(e) = save_index(d, &master, &index) {
        eprintln!("tempus: photo list not written yet ({e}); the safe opens empty");
    }
    Ok((master, index))
}

#[derive(Debug, PartialEq)]
pub enum OpenError {
    WrongPassword,
    Damaged(String),
}

/// The master key from the header alone, whether the safe is converted (`bound`), and
/// its key settings.
fn header_key(d: &Path, pw: &str) -> Result<(MasterKey, bool, Kdf), OpenError> {
    let damaged = |s: String| OpenError::Damaged(s);
    let bytes = std::fs::read(header_path(d)).map_err(|e| damaged(e.to_string()))?;
    let h: Header = serde_json::from_slice(&bytes).map_err(|e| damaged(e.to_string()))?;
    if h.format != FORMAT || !kdf_ok(&h) {
        return Err(damaged("unknown format or key settings".into()));
    }
    let salt = B64.decode(&h.salt).map_err(|_| damaged("salt".into()))?;
    let wrapped = B64.decode(&h.wrapped).map_err(|_| damaged("key".into()))?;
    let kdf = Kdf { m_kib: h.m_kib, t: h.t, p: h.p };
    let pk = secure::derive(pw.as_bytes(), &salt, kdf).map_err(|e| damaged(e.to_string()))?;
    let bound = !is_v1(&wrapped);
    let m = if bound { open_bound(&pk, HEADER_LABEL, &wrapped) } else { open_with(&pk, &wrapped) }
        .map_err(|_| OpenError::WrongPassword)?;
    Ok((MasterKey::new(Zeroizing::new(m.as_slice().try_into().map_err(|_| damaged("key length".into()))?)), bound, kdf))
}

/// New password for an open safe: checks the current one, then wraps the same key
/// anew. An error text, or None when done.
fn change_password(d: &Path, old: &str, new: &str, master: &[u8; 32], bound: bool) -> Option<String> {
    match header_key(d, old) {
        Err(OpenError::WrongPassword) => Some("The current password is wrong".to_owned()),
        // a read error is not a wrong password: say what it is
        Err(OpenError::Damaged(e)) => Some(format!("Could not read the safe, the old password stays: {e}")),
        // the header of another safe (put back meanwhile): not this key
        Ok((k, _, _)) if **k != *master => Some("The safe on disk is not the one that is open; nothing was changed".to_owned()),
        // never weaker than the safe was
        Ok((_, _, old_kdf)) => write_header(d, new, master, DEFAULT_KDF.at_least(old_kdf), bound)
            .err()
            .map(|e| format!("Saving failed, the old password stays: {e}")),
    }
}

pub fn unlock(d: &Path, pw: &str) -> Result<(MasterKey, Index), OpenError> {
    let (master, bound, kdf) = header_key(d, pw)?;
    let damaged = |s: String| OpenError::Damaged(s);
    let mut index: Index = match std::fs::read(index_path(d)) {
        Ok(b) => {
            let plain = read_index(&b, &master, bound).map_err(|e| damaged(format!("index: {e}")))?;
            serde_json::from_slice(&plain).map_err(|e| damaged(format!("index: {e}")))?
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Index { next_id: 1, photos: Vec::new(), bound },
        Err(e) => return Err(damaged(e.to_string())),
    };
    // a safe from before the name-bound format: its files are rewritten in it once,
    // then the old format is refused (else an old picture put back stays readable,
    // and one old file can stand in for another for ever)
    index.bound = bound
        || (convert_old_files(d, &master)
            && write_header(d, pw, &master, kdf, /* bound = */ true)
                .map_err(|e| eprintln!("tempus: could not mark the photo safe as converted ({e})"))
                .is_ok());
    // no list, or an older one put back from a backup: new pictures must not get the
    // names of ones still on disk (that would write over them)
    index.next_id = index.next_id.max(highest_id_on_disk(d) + 1);
    Ok((master, index))
}

/// The highest `<id>.img` / `<id>.thumb` in the safe's folder (0 = none).
/// Far above any real number of pictures, far below where the id counter overflows.
const MAX_PHOTO_ID: u64 = 1 << 48;

fn highest_id_on_disk(d: &Path) -> u64 {
    std::fs::read_dir(d)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let stem = name.strip_suffix(".img").or_else(|| name.strip_suffix(".thumb"))?;
            stem.parse::<u64>().ok()
        })
        // file names are not checked by anything: a stray "18446744073709551615.img"
        // would overflow `+ 1` (a panic in release builds) at every unlock
        .filter(|&id| id < MAX_PHOTO_ID)
        .max()
        .unwrap_or(0)
}

/// The safe's key file is still there. With the folder moved away while the safe is
/// open (a sync or clean-up tool), a save made it again with the list and pictures
/// alone, under a key nothing unwraps; afterwards Create refused and unlock said
/// "damaged". Failing keeps the list in memory (the sealed documents do the same).
fn require_header(d: &Path) -> io::Result<()> {
    if header_path(d).exists() {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::NotFound, "the photo safe's folder or its safe.json is gone"))
    }
}

pub fn save_index(d: &Path, master: &[u8; 32], index: &Index) -> io::Result<()> {
    require_header(d)?;
    let plain = store::to_json_private(index)?;
    write_sealed(&index_path(d), master, &plain)
}

fn read_index(bytes: &[u8], master: &[u8; 32], bound: bool) -> io::Result<Zeroizing<Vec<u8>>> {
    open_in(master, &label("index.bin"), bytes, bound)
}

fn open_in(master: &[u8; 32], label: &str, bytes: &[u8], bound: bool) -> io::Result<Zeroizing<Vec<u8>>> {
    if bound { open_bound(master, label, bytes) } else { open_named(master, label, bytes) }
}

/// Rewrite the safe's old-format files (list, pictures, thumbnails) in the name-bound
/// format. True when none is left (a file that does not open at all is damaged either
/// way and does not hold this up).
fn convert_old_files(d: &Path, master: &[u8; 32]) -> bool {
    let Ok(list) = std::fs::read_dir(d) else { return false };
    let mut all = true;
    for e in list.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        let ours = name == "index.bin" || name.ends_with(".img") || name.ends_with(".thumb");
        if !ours || !p.is_file() {
            continue;
        }
        // only the start first: a video is gigabytes, and only old files are rewritten
        let mut head = Vec::new();
        if std::fs::File::open(&p).and_then(|f| f.take(8).read_to_end(&mut head)).is_err() {
            all = false;
            continue;
        }
        if !is_v1(&head) {
            continue;
        }
        let Ok(b) = std::fs::read(&p) else {
            all = false;
            continue;
        };
        // lint-allow(swallowed-error): not ours or damaged: it would not open anyway and stays as it is
        let Ok(plain) = open_with(master, &b) else { continue };
        if let Err(e) = write_sealed(&p, master, &plain) {
            eprintln!("tempus: could not convert {} ({e})", p.display());
            all = false;
        }
    }
    all
}

/// What a file in the safe is sealed to: its name, so `3.img` cannot stand in for
/// `5.img`, a thumbnail for a picture, or a picture for the list.
fn label(name: &str) -> String {
    format!("photos/{name}")
}

fn label_of(p: &Path) -> String {
    label(&p.file_name().unwrap_or_default().to_string_lossy())
}

fn write_sealed(p: &Path, master: &[u8; 32], plain: &[u8]) -> io::Result<()> {
    secure::write_private(p, &seal_named(master, &label_of(p), plain)?)
}

/// A picture or thumbnail, sealed as a stream (padded, see [`crate::stream`]).
fn write_item(p: &Path, master: &[u8; 32], plain: &[u8]) -> io::Result<()> {
    require_header(p.parent().unwrap_or(Path::new(".")))?;
    secure::write_private(p, &stream::seal_bytes(master, &label_of(p), plain)?)
}

/// The file is a sealed stream (else one sealed block of an older Tempus).
fn is_stream_file(p: &Path) -> io::Result<bool> {
    let mut head = Vec::new();
    std::fs::File::open(p)?.take(8).read_to_end(&mut head)?;
    Ok(stream::is_stream(&head))
}

/// A picture or thumbnail, whole, in memory (never a video: see [`MAX_FILE`]).
fn read_sealed(p: &Path, master: &[u8; 32], bound: bool) -> io::Result<Zeroizing<Vec<u8>>> {
    if is_stream_file(p)? {
        return stream::Reader::open(p, master, &label_of(p))?.read_all(MAX_FILE);
    }
    open_in(master, &label_of(p), &std::fs::read(p)?, bound)
}

/// Write the original of a safe file to `dest` (Export): a video in pieces.
fn export_one(p: &Path, master: &[u8; 32], bound: bool, dest: &Path) -> io::Result<()> {
    if is_stream_file(p)? {
        let mut r = stream::Reader::open(p, master, &label_of(p))?;
        return secure::write_private_with(dest, |f| r.copy_to(f));
    }
    // write_private: its temp file is created exclusively (O_EXCL), as for a video above;
    // write_atomic followed a link planted at the guessable temp name in the picked folder
    read_sealed(p, master, bound).and_then(|b| secure::write_private(dest, &b))
}

/// The most a picture may have when decoded: 150 megapixels (a big phone panorama is
/// about 100), and 30 000 on a side.
const MAX_PIXELS: u64 = 150_000_000;
const MAX_SIDE: u32 = 30_000;

/// Decode a picture the right way up (phones store the turn in EXIF).
fn decode(bytes: &[u8]) -> Result<image::DynamicImage, String> {
    use image::ImageDecoder;
    let mut dec = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?
        .into_decoder()
        .map_err(|e| e.to_string())?;
    // the size is known before anything is allocated: a PNG of 40 000 x 40 000 pixels is a
    // few MB on disk and 6 GB decoded (the decoders have no limit of their own here, and an
    // out-of-memory abort ends the whole Tempus, which `catch_unwind` cannot stop)
    let (w, h) = dec.dimensions();
    if u64::from(w) * u64::from(h) > MAX_PIXELS || w.max(h) > MAX_SIDE {
        return Err(format!("that picture is too large ({w} x {h} pixels)"));
    }
    let turn = dec.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = image::DynamicImage::from_decoder(dec).map_err(|e| e.to_string())?;
    img.apply_orientation(turn);
    Ok(img)
}

/// The picture without its see-through parts, laid on a dark grey: a plain `to_rgb8`
/// keeps the colour under alpha 0, which is usually black, so a transparent PNG got
/// black patches in the grid (the viewer shows it right).
fn flatten_alpha(img: image::DynamicImage) -> image::RgbImage {
    const BG: u32 = 40;
    let rgba = img.to_rgba8();
    let mut out = image::RgbImage::new(rgba.width(), rgba.height());
    for (o, p) in out.pixels_mut().zip(rgba.pixels()) {
        let a = u32::from(p[3]);
        let mix = |c: u8| ((u32::from(c) * a + BG * (255 - a)) / 255) as u8;
        *o = image::Rgb([mix(p[0]), mix(p[1]), mix(p[2])]);
    }
    out
}

/// Put one picture or video into the safe. The original is not touched here.
pub fn import_one(d: &Path, master: &[u8; 32], id: u64, src: &Path) -> Result<Photo, String> {
    if is_video(src) {
        return import_video(d, master, id, src);
    }
    let meta = std::fs::metadata(src).map_err(|e| e.to_string())?;
    if meta.len() > MAX_FILE {
        return Err(format!("bigger than {} MB", MAX_FILE / 1024 / 1024));
    }
    let bytes = Zeroizing::new(std::fs::read(src).map_err(|e| e.to_string())?);
    let img = decode(&bytes).map_err(|e| format!("not a picture this app can read ({e})"))?;
    let thumb = flatten_alpha(img.thumbnail(THUMB, THUMB));
    let mut tbytes = Zeroizing::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut *tbytes, 85)
        .encode_image(&thumb)
        .map_err(|e| e.to_string())?;
    let ip = img_path(d, id);
    let tp = thumb_path(d, id);
    let io = |e: io::Error| e.to_string();
    // any failure from here on takes both files away again: no list names them, so
    // nothing would ever remove them (a full disk left one pair per picture)
    let stored = (|| {
        write_item(&ip, master, &bytes).map_err(io)?;
        write_item(&tp, master, &tbytes).map_err(io)?;
        // read it back before anyone relies on it (the original may be removed after this)
        // (just written in the bound format)
        let back = read_sealed(&ip, master, /* bound = */ true).map_err(io)?;
        if back.as_slice() != bytes.as_slice() {
            return Err("the stored copy did not read back the same".to_owned());
        }
        Ok(())
    })();
    if let Err(e) = stored {
        // lint-allow(drop-call-result): cleanup after a failure that is reported; a missing file is fine
        let _ = std::fs::remove_file(&ip);
        // lint-allow(drop-call-result): cleanup after a failure that is reported; a missing file is fine
        let _ = std::fs::remove_file(&tp);
        return Err(e);
    }
    Ok(Photo {
        id,
        name: src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        album: String::new(),
        added: chrono::Utc::now().timestamp(),
        w: img.width(),
        h: img.height(),
        bytes: meta.len(),
        video: false,
        secs: 0,
    })
}

/// Run a helper (ffprobe, ffmpeg) for at most [`TOOL_SECS`]; its output when it ended
/// well. None too when it is not installed.
/// The output is a frame of a private video (or facts about it): wiped when dropped, and
/// the smaller buffers `read_to_end` leaves behind as it grows are wiped too.
fn run_tool(cmd: &mut std::process::Command) -> Option<Zeroizing<Vec<u8>>> {
    use std::process::Stdio;
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        crate::wipe::wiping(|| {
            let mut b = Zeroizing::new(Vec::new());
            let _ = out.read_to_end(&mut b);
            b
        })
    });
    let until = std::time::Instant::now() + Duration::from_secs(TOOL_SECS);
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
    let bytes = reader.join().ok()?;
    status.filter(|s| s.success()).map(|_| bytes)
}

/// The path as ffmpeg must get it: `file:` + absolute, so a name such as "http:x" or
/// "-y" is never read as a protocol or an option.
fn ff_path(src: &Path) -> std::ffi::OsString {
    // lint-allow(swallowed-error): a path that cannot be resolved is still made absolute below for ffmpeg
    let abs = std::fs::canonicalize(src).unwrap_or_else(|_| src.to_path_buf());
    let mut s = std::ffi::OsString::from("file:");
    s.push(abs);
    s
}

struct VideoInfo {
    w: u32,
    h: u32,
    secs: f64,
}

/// What ffprobe says of a video: Ok(None) when ffprobe is not installed, Err when the
/// file has no picture track.
fn probe_video(src: &Path) -> Result<Option<VideoInfo>, String> {
    if std::process::Command::new("ffprobe").env_remove("TEMPUS_KEY_HEX").arg("-version").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().is_err() {
        return Ok(None);
    }
    let out = run_tool(
        std::process::Command::new("ffprobe").env_remove("TEMPUS_KEY_HEX")
            // files and pipes only: a "video" that is a playlist could name network URLs or
            // other local files, which ffprobe/ffmpeg would then read
            .args(["-protocol_whitelist", "file,pipe"])
            .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
            .arg("stream=width,height:stream_side_data=rotation:format=duration")
            .args(["-of", "json", "-i"])
            .arg(ff_path(src)),
    )
    .ok_or("not a video this app can read")?;
    let j: serde_json::Value = serde_json::from_slice(&out).map_err(|_| "not a video this app can read")?;
    let st = j["streams"].get(0).ok_or("no picture in this video")?;
    // (a value over u32 gave a wrapped size: out of range reads as unknown)
    let dim = |k: &str| u32::try_from(st[k].as_u64().unwrap_or(0)).unwrap_or(0);
    let (mut w, mut h) = (dim("width"), dim("height"));
    // phone videos are stored sideways with a turn to apply
    let turn = st["side_data_list"].as_array().into_iter().flatten().find_map(|s| s["rotation"].as_i64()).unwrap_or(0);
    if turn.rem_euclid(180) == 90 {
        (w, h) = (h, w);
    }
    let secs = j["format"]["duration"].as_str().and_then(|d| d.parse::<f64>().ok()).filter(|d| d.is_finite() && *d >= 0.0).unwrap_or(0.0);
    Ok(Some(VideoInfo { w, h, secs }))
}

/// A JPEG of one frame for the grid, or None (no ffmpeg, or no frame it could get).
fn video_thumb(src: &Path, secs: f64) -> Option<Zeroizing<Vec<u8>>> {
    let at = if secs > 2.0 { "1" } else { "0" };
    for at in [at, "0"] {
        let jpeg = run_tool(
            std::process::Command::new("ffmpeg").env_remove("TEMPUS_KEY_HEX")
                .args(["-nostdin", "-protocol_whitelist", "file,pipe", "-v", "error", "-ss", at, "-i"])
                .arg(ff_path(src))
                .args(["-frames:v", "1", "-vf"])
                .arg(format!("scale={THUMB}:{THUMB}:force_original_aspect_ratio=decrease"))
                .args(["-f", "image2pipe", "-c:v", "mjpeg", "-q:v", "4", "pipe:1"]),
        );
        // only what really is a picture goes in
        if let Some(j) = jpeg.filter(|j| image::load_from_memory(j).is_ok()) {
            return Some(j);
        }
    }
    None
}

/// Put one video into the safe: sealed in pieces as it is read (never whole in memory),
/// then read back and compared by SHA-256 before anyone relies on it.
fn import_video(d: &Path, master: &[u8; 32], id: u64, src: &Path) -> Result<Photo, String> {
    let info = probe_video(src)?;
    let thumb = video_thumb(src, info.as_ref().map_or(0.0, |i| i.secs));
    let ip = img_path(d, id);
    let tp = thumb_path(d, id);
    let io = |e: io::Error| e.to_string();
    let mut len = 0;
    let stored = (|| {
        let mut f = std::fs::File::open(src).map_err(io)?;
        len = f.metadata().map_err(io)?.len();
        if len > MAX_VIDEO {
            return Err(format!("bigger than {} GB", MAX_VIDEO >> 30));
        }
        let label = label_of(&ip);
        let mut hash = [0u8; 32];
        require_header(d).map_err(io)?;
        secure::write_private_with(&ip, |out| {
            hash = stream::seal_into(out, master, &label, &mut f, len)?;
            Ok(())
        })
        .map_err(io)?;
        if let Some(t) = &thumb {
            write_item(&tp, master, t).map_err(io)?;
        }
        if stream::Reader::open(&ip, master, &label).and_then(|mut r| r.hash()).map_err(io)? != hash {
            return Err("the stored copy did not read back the same".to_owned());
        }
        Ok(())
    })();
    if let Err(e) = stored {
        // lint-allow(drop-call-result): cleanup after a failure that is reported; a missing file is fine
        let _ = std::fs::remove_file(&ip);
        // lint-allow(drop-call-result): cleanup after a failure that is reported; a missing file is fine
        let _ = std::fs::remove_file(&tp);
        return Err(e);
    }
    Ok(Photo {
        id,
        name: src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        album: String::new(),
        added: chrono::Utc::now().timestamp(),
        w: info.as_ref().map_or(0, |i| i.w),
        h: info.as_ref().map_or(0, |i| i.h),
        bytes: len,
        video: true,
        secs: info.map_or(0, |i| i.secs.round().min(f64::from(u32::MAX)) as u32),
    })
}

fn has_ext(p: &Path, list: &[&str]) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| list.contains(&e.to_ascii_lowercase().as_str()))
}

fn is_video(p: &Path) -> bool {
    has_ext(p, &VIDEO_EXTENSIONS)
}

fn is_picture(p: &Path) -> bool {
    has_ext(p, &EXTENSIONS) || is_video(p)
}

/// A file name cut to at most 180 bytes (on a character boundary, extension kept): the
/// temp file of a save adds `.<pid>.<n>.tmp`, and 255 is the most a name may be.
fn clip_name(name: &str) -> String {
    const MAX: usize = 180;
    // what FAT and exFAT (USB sticks, SD cards) refuse in a name: else the export of
    // "Screenshot 10:30:00.png" to a stick failed with "Invalid argument"
    let name: &str = &name
        .chars()
        .map(|c| if c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\\') { '_' } else { c })
        .collect::<String>();
    if name.len() <= MAX {
        return name.to_owned();
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if e.len() <= 12 => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    let mut cut = MAX.saturating_sub(ext.len() + 6); // room for " (99)"
    while !stem.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{ext}", &stem[..cut])
}

/// A free file name in `dir` for `name` ("x.jpg", "x (2).jpg", ...).
fn free_name(dir: &Path, name: &str) -> PathBuf {
    let name = &clip_name(name);
    let p = dir.join(name);
    if !p.exists() {
        return p;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) => (s.to_owned(), format!(".{e}")),
        None => (name.to_owned(), String::new()),
    };
    (2..).map(|n| dir.join(format!("{stem} ({n}){ext}"))).find(|p| !p.exists()).unwrap_or(p)
}

// ------------------------------------------------------------------ background jobs

enum ImportMsg {
    Done(Photo, PathBuf, Seen),
    Failed(PathBuf, String),
}

struct Import {
    rx: Receiver<ImportMsg>,
    total: usize,
    done: usize,
    not_added: usize,
    failed: Vec<String>,
    remove_originals: bool,
    /// The album picked when the import started (switching albums meanwhile must not
    /// scatter the pictures).
    album: Option<String>,
    /// The safe locked while adding: the key and list, off screen, so the pictures still
    /// being added go into the list. Wiped when the import is done.
    kept: Option<Box<Opened>>,
    /// The last save of the list failed: it holds pictures the file on disk does not.
    unsaved: bool,
    /// Folders and files that are no picture or video, left out at the start: said at
    /// the end (they vanished without a word).
    left_out: usize,
}

/// "1 picture", "3 pictures": a count for the messages.
fn items(n: usize) -> String {
    if n == 1 { "1 picture".into() } else { format!("{n} pictures") }
}

/// The answer of the file picker: the files, or None when cancelled.
type Picked = Option<Vec<PathBuf>>;

fn zenity_paths(args: &[&str]) -> Option<Vec<PathBuf>> {
    let out = crate::store::dialog(args).output().ok()?;
    out.status.success().then(|| paths_of(&out.stdout))
}

/// The files zenity picked (one per line), byte for byte: a name that is not UTF-8
/// (an old camera card, a zip) is no lossy U+FFFD copy that then is not found.
fn paths_of(raw: &[u8]) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    raw.split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| PathBuf::from(std::ffi::OsStr::from_bytes(l)))
        .collect()
}

/// Remove an original that is now in the safe. A link is refused: removing it would
/// leave the picture itself where it was while the safe says the original is gone.
/// An original as it was just before it was read: it is removed only while it still is
/// that file (a recording still being written, or a picture a sync tool replaced, is not).
#[derive(Clone, Copy, PartialEq, Debug)]
struct Seen {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
}

impl Seen {
    fn of(src: &Path) -> std::io::Result<Seen> {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(src)?;
        Ok(Seen { dev: m.dev(), ino: m.ino(), len: m.len(), mtime: (m.mtime(), m.mtime_nsec()) })
    }
}

fn remove_original(src: &Path, seen: Seen) -> std::io::Result<()> {
    if std::fs::symlink_metadata(src)?.file_type().is_symlink() {
        return Err(std::io::Error::other("it is a link; the picture it points to is still there"));
    }
    if Seen::of(src)? != seen {
        return Err(std::io::Error::other("it changed while it was added"));
    }
    std::fs::remove_file(src)
}

/// Run `f` on a thread; its answer arrives on the receiver.
fn background<T: Send + 'static>(ctx: &egui::Context, f: impl FnOnce() -> T + Send + 'static) -> Receiver<T> {
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let _ = tx.send(f());
        ctx.request_repaint();
    });
    rx
}

// ------------------------------------------------------------------ the page

struct Opened {
    master: MasterKey,
    index: Index,
}

/// File names and albums are private (they are sealed in index.bin): wiped when the safe
/// locks, as the sealed documents are, not handed back to the heap as they were.
impl Drop for Opened {
    fn drop(&mut self) {
        for p in &mut self.index.photos {
            p.name.zeroize();
            p.album.zeroize();
        }
    }
}

pub struct PhotosUi {
    dir: PathBuf,
    open: Option<Box<Opened>>,
    pw: Zeroizing<String>,
    pw2: Zeroizing<String>,
    pw3: Zeroizing<String>,
    msg: Option<(String, bool)>,
    last_active: crate::boot::Boot,
    /// When the unlock field got its first character (see `boot::typed_left`).
    typed_since: Option<crate::boot::Boot>,
    changing_pw: bool,
    /// None = every photo, Some("") = no album, Some(name) = that album.
    album: Option<String>,
    thumbs: HashMap<u64, TextureHandle>,
    /// The grid pass in which each thumbnail was last drawn.
    thumb_used: HashMap<u64, u64>,
    grid_pass: u64,
    /// The picture asked for while another one was still being decoded: started when
    /// that one ends (one decode at a time, also while an arrow key is held down).
    full_next: Option<u64>,
    thumb_failed: HashSet<u64>,
    view: Option<u64>,
    full: Option<(u64, TextureHandle)>,
    full_job: Option<(u64, Receiver<Result<egui::ColorImage, String>>)>,
    /// The picture the viewer is on could not be decoded (id, why): said in the viewer, which
    /// stays open, so the arrows go on to the next one.
    full_failed: Option<(u64, String)>,
    import: Option<Import>,
    /// The file picker, with the album picked when "+ Add" was pressed (the album
    /// list stays usable while the picker is open).
    pick: Option<(Option<String>, Receiver<Picked>)>,
    export: Option<(Vec<u64>, Receiver<Option<PathBuf>>)>,
    /// Pictures being written out: (written, problems, folder). Off the UI thread, so a
    /// big album does not freeze the window and the auto-lock.
    export_job: Option<Receiver<(usize, Vec<String>, PathBuf)>>,
    /// Unlock running off the UI thread: the key derivation, and on the first unlock of
    /// an old safe the rewrite of every picture.
    unlocking: Option<Receiver<Result<(MasterKey, Index), OpenError>>>,
    /// A new safe being made off the UI thread (its key derivation takes a second).
    creating: Option<Receiver<io::Result<(MasterKey, Index)>>>,
    /// The running unlock is no longer wanted (the safe had to stay locked): its answer
    /// is thrown away when it comes. Not dropped at once: the thread runs on (it may be
    /// converting an old safe and writes its header at the end), and a second unlock
    /// started meanwhile could have its password change undone by it.
    unlock_unwanted: bool,
    /// A password change running in the background (two key derivations); its answer: an
    /// error text, or None when done.
    pw_job: Option<Receiver<Option<String>>>,
    /// The off-screen list of an import that ended while it could not be handed over:
    /// an unlock still running (it read the list from disk before the last pictures
    /// were saved), or a list that could not be saved. The next unlock takes it.
    parked: Option<Box<Opened>>,
    /// Put the cursor back in the password field (after a wrong password).
    focus_pw: bool,
    remove_originals: bool,
    confirm_delete: bool,
    album_edit: String,
    /// A video playing in mpv / VLC (stopped when the safe locks).
    player: Option<videoplay::Player>,
}

impl Default for PhotosUi {
    fn default() -> Self {
        Self::with_dir(dir())
    }
}

impl PhotosUi {
    pub fn with_dir(dir: PathBuf) -> Self {
        Self {
            dir,
            open: None,
            pw: crate::store::secret_field(),
            pw2: crate::store::secret_field(),
            pw3: crate::store::secret_field(),
            msg: None,
            last_active: crate::boot::Boot::now(),
            typed_since: None,
            changing_pw: false,
            album: None,
            thumbs: HashMap::new(),
            thumb_used: HashMap::new(),
            grid_pass: 0,
            full_next: None,
            thumb_failed: HashSet::new(),
            view: None,
            full: None,
            full_job: None,
            full_failed: None,
            import: None,
            pick: None,
            export: None,
            export_job: None,
            unlocking: None,
            creating: None,
            unlock_unwanted: false,
            pw_job: None,
            parked: None,
            focus_pw: false,
            remove_originals: false,
            confirm_delete: false,
            album_edit: String::new(),
            player: None,
        }
    }

    fn clear_fields(&mut self) {
        secure::clear_typed([&mut self.pw, &mut self.pw2, &mut self.pw3]);
    }

    /// Lock: forget the key, the list and every decoded picture, at once. Photos still
    /// being added keep going off screen (they need the key and the list); those two
    /// are forgotten as soon as that is done.
    pub fn lock(&mut self) {
        // a message can name pictures or paths: not on the locked screen. Only when the
        // safe was open: streamer mode calls this every frame and would wipe every
        // later (count-only) message at once
        if self.open.is_some() {
            crate::store::forget_typed_text();
            self.msg = None;
        }
        if self.export.take().is_some() {
            self.msg = Some(("Export cancelled: the photo safe locked".into(), true));
        }
        if let Some(imp) = &mut self.import
            && imp.kept.is_none()
        {
            imp.kept = self.open.take();
        }
        self.open = None;
        // an unlock still running is not wanted any more (streamer mode came on): its
        // answer would open the safe whenever the page is drawn next
        if self.unlocking.is_some() {
            self.unlock_unwanted = true;
        }
        // a list kept for the next unlock: only while it holds pictures not on disk
        // (else it is only the key, in memory while the safe shows locked)
        self.drop_saved_parked();
        // the player and its server go with the key (closes the player window)
        self.player = None;
        self.thumbs.clear();
        self.thumb_used.clear();
        self.thumb_failed.clear();
        self.view = None;
        self.full = None;
        self.full_job = None;
        self.full_next = None;
        self.full_failed = None;
        self.changing_pw = false;
        self.confirm_delete = false;
        self.clear_fields();
    }

    pub fn tick(&mut self, ctx: &egui::Context, minutes: u32) {
        self.poll_jobs(ctx);
        let limit = Duration::from_secs(u64::from(minutes.max(1)) * 60);
        if self.open.is_none() {
            // a password typed on the locked safe but never sent: wiped after the lock time
            let typed = !(self.pw.is_empty() && self.pw2.is_empty() && self.pw3.is_empty());
            match crate::boot::typed_left(&mut self.typed_since, typed, limit) {
                Some(left) if left.is_zero() => self.clear_fields(),
                Some(left) => ctx.request_repaint_after(left),
                None => {}
            }
            return;
        }
        self.typed_since = None;
        // a video playing is the safe in use (the auto-lock would stop it mid-film);
        // Lock, streamer mode and quitting still stop it at once
        self.reap_player();
        if self.player.is_some() {
            self.last_active = crate::boot::Boot::now();
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        if self.last_active.elapsed() >= limit {
            self.lock();
            self.msg = Some((format!("Locked after {} min without use", minutes.max(1)), false));
            return;
        }
        if crate::store::used_now(ctx, "photos") {
            self.last_active = crate::boot::Boot::now();
        }
        ctx.request_repaint_after(limit.saturating_sub(self.last_active.elapsed()));
    }

    /// Save the list; false (and a message) when that failed.
    fn save(&mut self) -> bool {
        if let Some(o) = &self.open
            && let Err(e) = save_index(&self.dir, &o.master, &o.index)
        {
            self.msg = Some((format!("Saving the list failed: {e}"), true));
            return false;
        }
        true
    }

    fn message(&self, ui: &mut egui::Ui) {
        theme::message(ui, self.msg.as_ref());
    }

    // ---------------------------------------------------------- jobs

    fn start_import(&mut self, ctx: &egui::Context, files: Vec<PathBuf>, album: Option<String>) {
        let Some(o) = &mut self.open else { return };
        if self.import.is_some() {
            self.msg = Some(("Still adding the last pictures; try again when that is done".into(), true));
            return;
        }
        let (files, folders): (Vec<PathBuf>, Vec<PathBuf>) = files.into_iter().partition(|p| p.is_file());
        let folders = folders.iter().filter(|p| p.is_dir()).count();
        let (pics, other): (Vec<PathBuf>, Vec<PathBuf>) = files.into_iter().partition(|p| is_picture(p));
        if pics.is_empty() {
            self.msg = Some((
                if other.is_empty() && folders > 0 {
                    // a dropped folder said "No files picked"
                    "Folders cannot be added: open the folder and drop or pick the pictures in it".into()
                } else if other.is_empty() {
                    "No files picked".into()
                } else {
                    format!("Only pictures and videos can go in ({}, {})", EXTENSIONS.join(", "), VIDEO_EXTENSIONS.join(", "))
                },
                true,
            ));
            return;
        }
        // reserve the ids now, so the list and the files never disagree
        o.index.next_id = o.index.next_id.max(1);
        let first = o.index.next_id;
        o.index.next_id += pics.len() as u64;
        let master = o.master.clone();
        let d = self.dir.clone();
        let (tx, rx) = mpsc::channel();
        let total = pics.len();
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            for (i, p) in pics.into_iter().enumerate() {
                // taken before the read: a change during it shows as a different file
                let seen = match Seen::of(&p) {
                    Ok(s) => s,
                    Err(e) => {
                        if tx.send(ImportMsg::Failed(p, e.to_string())).is_err() {
                            break;
                        }
                        continue;
                    }
                };
                // a picture that makes the decoder panic fails alone, not the whole batch
                let one = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    import_one(&d, &master, first + i as u64, &p)
                }))
                .unwrap_or_else(|_| {
                    // a panic after the first file was written left <id>.img / <id>.thumb on
                    // disk with no entry in the list: gone for good, and the id is spent
                    // lint-allow(drop-call-result): cleanup after a failure that is reported; a missing file is fine
                    let _ = std::fs::remove_file(img_path(&d, first + i as u64));
                    // lint-allow(drop-call-result): cleanup after a failure that is reported; a missing file is fine
                    let _ = std::fs::remove_file(thumb_path(&d, first + i as u64));
                    Err("cannot read this picture".into())
                });
                let msg = match one {
                    Ok(photo) => ImportMsg::Done(photo, p, seen),
                    Err(e) => ImportMsg::Failed(p, e),
                };
                if tx.send(msg).is_err() {
                    break;
                }
                ctx2.request_repaint();
            }
        });
        let left_out = other.len() + folders;
        self.import = Some(Import { rx, total, done: 0, not_added: 0, failed: Vec::new(), remove_originals: self.remove_originals, album, kept: None, unsaved: false, left_out });
        self.msg = None;
        self.save();
    }

    /// The answer of an unlock running in the background (from `tick`: also while
    /// another page is shown, so an import ending meanwhile hands its list over).
    fn poll_unlock(&mut self) {
        let answer = match &self.unlocking {
            Some(rx) => match rx.try_recv() {
                Ok(res) => res,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Err(OpenError::Damaged("the unlock stopped".into())),
            },
            None => return,
        };
        self.unlocking = None;
        if std::mem::take(&mut self.unlock_unwanted) {
            // (the key in it is wiped as it drops)
            self.drop_saved_parked();
            return;
        }
        match answer {
            Ok((master, index)) => {
                // still adding off screen, or a list parked when an import ended: that
                // list is the newest (the one read from disk may lack its last pictures)
                let kept = self.import.as_mut().and_then(|imp| imp.kept.take()).or_else(|| self.parked.take());
                self.parked = None;
                self.msg = None;
                let opened = match kept {
                    Some(mut k) => {
                        k.index.bound = index.bound;
                        if let Err(e) = save_index(&self.dir, &k.master, &k.index) {
                            self.msg = Some((format!("Saving the photo list failed: {e}"), true));
                        }
                        k
                    }
                    None => Box::new(Opened { master, index }),
                };
                self.open = Some(opened);
                self.last_active = crate::boot::Boot::now();
            }
            Err(OpenError::WrongPassword) => {
                self.msg = Some(("Wrong password".into(), true));
                self.focus_pw = true;
                self.drop_saved_parked();
            }
            Err(OpenError::Damaged(e)) => {
                self.msg = Some((format!("The safe cannot be read ({e}); it was left as it is"), true));
                self.drop_saved_parked();
            }
        }
    }

    fn poll_create(&mut self) {
        let answer = match &self.creating {
            Some(rx) => match rx.try_recv() {
                Ok(res) => res,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Err(io::Error::other("it stopped")),
            },
            None => return,
        };
        self.creating = None;
        match answer {
            Ok((master, index)) => {
                self.open = Some(Box::new(Opened { master, index }));
                self.last_active = crate::boot::Boot::now();
                self.msg = Some(("Created. Add pictures and videos with + Add or drop them on the window.".into(), false));
            }
            Err(e) => self.msg = Some((format!("Could not create the safe: {e}"), true)),
        }
    }

    /// Let go of a parked list (and its key) once it is on disk: tried once more here.
    fn drop_saved_parked(&mut self) {
        if let Some(k) = &self.parked
            && (self.unlocking.is_none() || self.unlock_unwanted)
            && save_index(&self.dir, &k.master, &k.index).is_ok()
        {
            self.parked = None;
        }
    }

    fn poll_jobs(&mut self, ctx: &egui::Context) {
        self.poll_unlock();
        self.poll_create();
        if let Some(rx) = &self.pw_job {
            let answer = match rx.try_recv() {
                Ok(a) => Some(a),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Some("The password change stopped; the old password stays".to_owned())),
            };
            if let Some(err) = answer {
                self.pw_job = None;
                // the fields are the Change form's only while that form is open: after a
                // Lock the same fields hold what is being typed on the unlock screen, and
                // the answer of the job (a second later) wiped it
                let form_open = self.open.is_some() && self.changing_pw;
                self.msg = Some(match err {
                    Some(e) => {
                        // the current password was the typo: only it is typed again
                        if form_open {
                            self.pw.zeroize();
                            crate::store::forget_typed_text();
                        }
                        (e, true)
                    }
                    None => {
                        self.changing_pw = false;
                        if form_open {
                            self.clear_fields();
                        }
                        ("Password changed".into(), false)
                    }
                });
            }
        }
        // the file picker
        if let Some((_, rx)) = &self.pick {
            match rx.try_recv() {
                Ok(answer) => {
                    let album = self.pick.take().and_then(|(album, _)| album);
                    if answer.is_some() && self.open.is_none() {
                        // locked while the picker was open: say so (no file names on
                        // the locked screen), else the pick just vanished
                        self.msg = Some(("The safe locked before the pictures were picked; add them again".into(), true));
                    } else if let Some(files) = answer {
                        self.start_import(ctx, files, album);
                    }
                }
                Err(TryRecvError::Disconnected) => self.pick = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        // adding pictures
        let mut finished = false;
        if let Some(imp) = &mut self.import {
            // the photos that came in this frame: the list is saved once for all of them
            // (it is encrypted and written whole: once per photo made a big import stutter)
            let mut added: Vec<(PathBuf, Seen)> = Vec::new();
            loop {
                match imp.rx.try_recv() {
                    Ok(ImportMsg::Done(mut photo, src, seen)) => {
                        imp.done += 1;
                        // on screen, or kept off screen when the safe locked meanwhile
                        if let Some(o) = self.open.as_mut().or(imp.kept.as_mut()) {
                            // added while an album is picked: into that album
                            if let Some(a) = &imp.album {
                                photo.album = a.clone();
                            }
                            o.index.photos.push(photo);
                            added.push((src, seen));
                        }
                    }
                    Ok(ImportMsg::Failed(src, e)) => {
                        imp.done += 1;
                        imp.not_added += 1;
                        let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        imp.failed.push(format!("{name}: {e}"));
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        finished = true;
                        break;
                    }
                }
            }
            if !added.is_empty()
                && let Some(o) = self.open.as_mut().or(imp.kept.as_mut())
            {
                // the originals go only once the list with their photos is saved
                let saved = save_index(&self.dir, &o.master, &o.index);
                imp.unsaved = saved.is_err();
                match saved {
                    Ok(()) if imp.remove_originals => {
                        for (src, seen) in &added {
                            // the desktop's preview and name of it go too
                            // (before the file: they are found by its path)
                            crate::traces::remove_thumbnails(src);
                            crate::traces::forget_recent(src);
                            if let Err(e) = remove_original(src, *seen) {
                                imp.failed.push(format!("{}: kept the original ({e})", src.display()));
                            }
                        }
                    }
                    Ok(()) => {}
                    Err(e) => imp.failed.push(format!("saving the list: {e}")),
                }
            }
        }
        if finished && let Some(mut imp) = self.import.take() {
            if let Some(k) = imp.kept.take() {
                if imp.unsaved && let Err(e) = save_index(&self.dir, &k.master, &k.index) {
                    eprintln!("tempus: photo list still not saved ({e})");
                } else {
                    imp.unsaved = false;
                }
                // wiped here, unless an unlock still reads the old list or
                // this one is not on disk: then the next unlock takes it
                if self.unlocking.is_some() || imp.unsaved {
                    self.parked = Some(k);
                }
            }
            let ok = imp.done - imp.not_added;
            let left_out = match imp.left_out {
                0 => String::new(),
                1 => " (1 folder or other file left out)".into(),
                n => format!(" ({n} folders or other files left out)"),
            };
            self.msg = Some(if imp.done < imp.total {
                // the import stopped early: never report the rest as added
                (format!("Adding stopped after {} of {}; {} added", imp.done, imp.total, items(ok)), true)
            } else if imp.failed.is_empty() {
                (
                    format!(
                        "Added {}{}{left_out}",
                        items(ok),
                        if imp.remove_originals { "; the originals were removed" } else { "" }
                    ),
                    false,
                )
            } else if self.open.is_none() {
                // locked meanwhile: the problems name files, so only the counts
                (format!("Added {ok} of {}{left_out}. Some pictures had problems.", imp.total), true)
            } else {
                (format!("Added {ok} of {}{left_out}. Problems: {}", imp.total, imp.failed.join("; ")), true)
            });
        }
        if let Some((ids, rx)) = &self.export {
            match rx.try_recv() {
                Ok(answer) => {
                    let ids = ids.clone();
                    self.export = None;
                    if let Some(folder) = answer {
                        self.export_to(ctx, &ids, &folder);
                    }
                }
                Err(TryRecvError::Disconnected) => self.export = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.export_job {
            match rx.try_recv() {
                Ok((n, errs, folder)) => {
                    self.export_job = None;
                    self.msg = Some(if errs.is_empty() && self.open.is_none() {
                        // locked meanwhile: no folder path on the locked screen either
                        (format!("Exported {} (not encrypted there)", items(n)), false)
                    } else if errs.is_empty() {
                        (format!("Exported {} to {} (not encrypted there)", items(n), folder.display()), false)
                    } else if self.open.is_none() {
                        // locked meanwhile: the problems name files, so only the counts
                        (format!("Exported {n}; {} had problems", items(errs.len())), true)
                    } else {
                        (format!("Exported {n}; problems: {}", errs.join("; ")), true)
                    });
                }
                Err(TryRecvError::Disconnected) => {
                    self.export_job = None;
                    self.msg = Some(("The export stopped before it was done".into(), true));
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        // the big picture
        if let Some((id, rx)) = &self.full_job {
            let id = *id;
            // the viewer moved on meanwhile: this one is not shown
            let wanted = self.full_next.is_none() && self.view == Some(id);
            match rx.try_recv() {
                Ok(Ok(img)) => {
                    if wanted {
                        let tex = ctx.load_texture(format!("photo-{id}"), img, egui::TextureOptions::LINEAR);
                        self.full = Some((id, tex));
                    }
                    self.full_job = None;
                }
                Ok(Err(e)) => {
                    if wanted {
                        // said in the viewer, not "back to the grid": the arrows still go on
                        // (no endless "Opening…" either: that arm shows this instead)
                        self.full_failed = Some((id, e));
                    }
                    self.full_job = None;
                }
                Err(TryRecvError::Disconnected) => {
                    // the decoder stopped without an answer: say so, no endless spinner
                    if wanted {
                        self.full_failed = Some((id, "the decoder stopped without an answer".into()));
                    }
                    self.full_job = None;
                }
                Err(TryRecvError::Empty) => {}
            }
            // the picture asked for while that one was decoding (if still on screen)
            if self.full_job.is_none()
                && let Some(next) = self.full_next.take()
                && self.view == Some(next)
            {
                self.show_full(ctx, next);
            }
        }
    }

    fn export_to(&mut self, ctx: &egui::Context, ids: &[u64], folder: &Path) {
        let Some(o) = &self.open else { return };
        let by_id: std::collections::HashMap<u64, &Photo> = o.index.photos.iter().map(|p| (p.id, p)).collect();
        let list: Vec<(PathBuf, String)> = ids
            .iter()
            .filter_map(|id| {
                let p = by_id.get(id)?;
                let name = if p.name.is_empty() { format!("photo-{id}.jpg") } else { p.name.clone() };
                Some((img_path(&self.dir, *id), name))
            })
            .collect();
        // deleted while the folder picker was open: said, not reported as a success
        if list.is_empty() {
            self.msg = Some(("Those pictures were deleted meanwhile: nothing was exported".into(), true));
            return;
        }
        let gone = ids.len() - list.len();
        let master = o.master.clone();
        let bound = o.index.bound;
        let folder = folder.to_path_buf();
        self.export_job = Some(background(ctx, move || {
            let mut n = 0;
            let mut errs = Vec::new();
            if gone > 0 {
                errs.push(format!("{} deleted meanwhile", items(gone)));
            }
            for (path, name) in list {
                let res = export_one(&path, &master, bound, &free_name(&folder, &name));
                match res {
                    Ok(()) => n += 1,
                    Err(e) => errs.push(format!("{name}: {e}")),
                }
            }
            (n, errs, folder)
        }));
        self.msg = Some(("Exporting…".into(), false));
    }

    fn ask_export(&mut self, ctx: &egui::Context, ids: Vec<u64>) {
        if self.export.is_some() || self.export_job.is_some() || ids.is_empty() {
            return;
        }
        // byte for byte like the file picker: a folder name that is not UTF-8 must not
        // turn into a new, lossy-named folder
        let rx = background(ctx, || {
            zenity_paths(&["--file-selection", "--directory", "--title=Export to (the files are saved there NOT encrypted)"])
                .and_then(|v| v.into_iter().next())
        });
        self.export = Some((ids, rx));
    }

    fn ask_files(&mut self, ctx: &egui::Context) {
        if self.pick.is_some() {
            return;
        }
        let filter = format!(
            "--file-filter=Pictures and videos | {}",
            EXTENSIONS
                .iter()
                .chain(VIDEO_EXTENSIONS.iter())
                .flat_map(|e| [format!("*.{e}"), format!("*.{}", e.to_uppercase())])
                .collect::<Vec<_>>()
                .join(" ")
        );
        let rx = background(ctx, move || {
            zenity_paths(&["--file-selection", "--multiple", "--separator=\n", "--title=Add pictures or videos to the photo safe", &filter])
        });
        self.pick = Some((self.album.clone(), rx));
    }

    fn show_full(&mut self, ctx: &egui::Context, id: u64) {
        self.view = Some(id);
        self.confirm_delete = false;
        // a failure is about one picture: another one gets its own try
        self.full_failed = None;
        self.album_edit = self
            .open
            .as_ref()
            .and_then(|o| o.index.photos.iter().find(|p| p.id == id))
            .map(|p| p.album.clone())
            .unwrap_or_default();
        if self.full.as_ref().is_some_and(|(f, _)| *f == id) {
            return;
        }
        self.full = None;
        // a video is not decoded here: the viewer shows its thumbnail and a Play button
        if self.open.as_ref().and_then(|o| o.index.photos.iter().find(|p| p.id == id)).is_some_and(|p| p.video) {
            self.full_next = None;
            return;
        }
        if let Some((busy, _)) = &self.full_job {
            // this one is already being decoded: wait for it; else after it
            self.full_next = (*busy != id).then_some(id);
            return;
        }
        self.full_next = None;
        let Some(o) = &self.open else { return };
        let master = o.master.clone();
        let bound = o.index.bound;
        let p = img_path(&self.dir, id);
        let rx = background(ctx, move || {
            let bytes = read_sealed(&p, &master, bound).map_err(|e| e.to_string())?;
            let mut img = decode(&bytes)?;
            if img.width() > VIEW_MAX || img.height() > VIEW_MAX {
                img = img.resize(VIEW_MAX, VIEW_MAX, image::imageops::FilterType::Triangle);
            }
            let rgba = img.to_rgba8();
            Ok(egui::ColorImage::from_rgba_unmultiplied(
                [rgba.width() as usize, rgba.height() as usize],
                rgba.as_raw(),
            ))
        });
        self.full_job = Some((id, rx));
    }

    fn thumb(&mut self, ctx: &egui::Context, id: u64, budget: &mut usize) -> Option<TextureHandle> {
        if let Some(t) = self.thumbs.get(&id) {
            self.thumb_used.insert(id, self.grid_pass);
            return Some(t.clone());
        }
        if self.thumb_failed.contains(&id) || *budget == 0 {
            return None;
        }
        *budget -= 1;
        let o = self.open.as_ref()?;
        let res = read_sealed(&thumb_path(&self.dir, id), &o.master, o.index.bound)
            .map_err(|e| e.to_string())
            .and_then(|b| image::load_from_memory(&b).map_err(|e| e.to_string()));
        match res {
            Ok(img) => {
                let rgba = img.to_rgba8();
                let ci = egui::ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw());
                let tex = ctx.load_texture(format!("thumb-{id}"), ci, egui::TextureOptions::LINEAR);
                self.thumbs.insert(id, tex.clone());
                self.thumb_used.insert(id, self.grid_pass);
                Some(tex)
            }
            Err(_) => {
                self.thumb_failed.insert(id);
                None
            }
        }
    }

    // ---------------------------------------------------------- drawing

    pub fn page_ui(&mut self, ui: &mut egui::Ui) {
        if self.open.is_none() {
            // files dropped on the locked safe: said, not silently dropped (no names on
            // the locked screen)
            if ui.ctx().input(|i| !i.raw.dropped_files.is_empty()) {
                self.msg = Some(("Unlock the safe first, then drop the files again".into(), true));
            }
            ui.vertical_centered(|ui| {
                ui.add_space(40.0);
                ui.label(RichText::new("Photo safe").size(26.0).strong());
                ui.add_space(8.0);
                ui.allocate_ui(egui::vec2(380.0, 300.0), |ui| self.locked_ui(ui));
            });
            return;
        }
        let ctx = ui.ctx().clone();
        // pictures dropped on the window go in
        let dropped: Vec<PathBuf> =
            ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        if !dropped.is_empty() {
            let album = self.album.clone();
            self.start_import(&ctx, dropped, album);
        }
        if self.view.is_some() {
            self.viewer_ui(ui);
        } else {
            self.grid_ui(ui);
        }
    }

    fn locked_ui(&mut self, ui: &mut egui::Ui) {
        let exists = header_path(&self.dir).exists();
        let w = ui.available_width().min(300.0);
        if self.creating.is_some() {
            // (its header may be on disk already: not the Unlock page yet)
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Creating the safe…").small().color(theme::MUTED));
            });
            return;
        }
        if exists {
            ui.label("The photo safe has a password of its own.");
            let r = ui.add(egui::TextEdit::singleline(&mut *self.pw).password(true).hint_text("password").desired_width(w));
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(EKey::Enter));
            let busy = self.unlocking.is_some();
            let pressed = ui.add_enabled(!busy, egui::Button::new("Unlock")).clicked() || (enter && !busy);
            // Enter on an empty field ended its focus and nothing took it back
            if enter && self.pw.is_empty() {
                r.request_focus();
            }
            if pressed && !self.pw.is_empty() {
                let (dir, pw) = (self.dir.clone(), Zeroizing::new((*self.pw).clone()));
                self.unlocking = Some(background(ui.ctx(), move || unlock(&dir, &pw)));
                self.clear_fields();
            }
            if busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("Unlocking…").small().color(theme::MUTED));
                });
            }
            if std::mem::take(&mut self.focus_pw) {
                r.request_focus();
            }
            if let Some(imp) = &self.import {
                ui.label(RichText::new(format!("Adding pictures: {} of {}", imp.done, imp.total)).small().color(theme::MUTED));
            }
        } else {
            ui.label("Keep private pictures and videos here, encrypted, behind a password of their own.");
            ui.label(
                RichText::new("Pick a password for the safe. It cannot be recovered: forget it and the pictures are gone.")
                    .small()
                    .color(theme::MUTED),
            );
            let r1 = ui.add(
                egui::TextEdit::singleline(&mut *self.pw)
                    .password(true)
                    .hint_text(format!("new password (at least {MIN_PASSWORD})"))
                    .desired_width(w),
            );
            // the strength under the first field, as for the sealed documents (one line
            // always, so the field below does not jump while typing)
            let (score, word) = secure::strength(&self.pw);
            let line = if self.pw.is_empty() { " ".to_owned() } else { format!("strength: {word}") };
            ui.label(RichText::new(line).small().color(if score >= 3 { theme::ENTRY } else { theme::FOLLOW }));
            let r = ui.add(egui::TextEdit::singleline(&mut *self.pw2).password(true).hint_text("the same again").desired_width(w));
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(EKey::Enter));
            // Enter in the first field goes on to the second (it only dropped the focus), and
            // a refused Enter leaves the field that has to change under the cursor
            if r1.lost_focus() && ui.input(|i| i.key_pressed(EKey::Enter)) {
                r.request_focus();
            }
            if ui.button("Create the safe").clicked() || enter {
                if self.pw.chars().count() < MIN_PASSWORD {
                    self.msg = Some((format!("Use at least {MIN_PASSWORD} characters"), true));
                    if enter {
                        r1.request_focus();
                    }
                } else if *self.pw != *self.pw2 {
                    self.msg = Some(("The two passwords differ".into(), true));
                    if enter {
                        r.request_focus();
                    }
                } else {
                    // the key derivation (64 MiB, a second or so) runs off the UI thread
                    let (dir, pw) = (self.dir.clone(), Zeroizing::new((*self.pw).clone()));
                    self.creating = Some(background(ui.ctx(), move || create(&dir, &pw, DEFAULT_KDF)));
                    self.msg = None;
                    self.clear_fields();
                }
            }
        }
        self.message(ui);
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, shown: &[u64]) {
        let ctx = ui.ctx().clone();
        // wraps: in one row, Lock and Change password fell off the window at its minimum
        // width, at a big zoom, or with a long album name
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Photo safe").size(22.0).strong());
            ui.add_space(12.0);
            let adding = self.import.is_some() || self.pick.is_some();
            if ui
                .add_enabled(!adding, egui::Button::new(RichText::new("+ Add pictures or videos").color(theme::FOLLOW)))
                .on_hover_text("Or drop picture and video files on this window")
                .clicked()
            {
                self.ask_files(&ctx);
            }
            ui.checkbox(&mut self.remove_originals, "remove the originals after adding")
                .on_hover_text(
                    "Each original is deleted once its encrypted copy is stored and read back, \
                     with the desktop's thumbnail of it and its line in the recently used files. \
                     A normal delete: on an SSD/HDD the old data may still be recoverable with special tools.",
                );
            let albums = self.albums();
            let label = match &self.album {
                None => "All pictures".to_owned(),
                Some(a) if a.is_empty() => "(no album)".to_owned(),
                Some(a) => a.clone(),
            };
            egui::ComboBox::from_id_salt("photo-album").width(160.0).truncate().selected_text(label).show_ui(ui, |ui| {
                ui.selectable_value(&mut self.album, None, "All pictures");
                for a in &albums {
                    ui.selectable_value(&mut self.album, Some(a.clone()), a);
                }
                ui.selectable_value(&mut self.album, Some(String::new()), "(no album)");
            });
            if ui.add_enabled(!shown.is_empty() && self.export.is_none() && self.export_job.is_none(), egui::Button::new("Export shown")).clicked() {
                self.ask_export(&ctx, shown.to_vec());
            }
            if ui.button("Lock").clicked() {
                self.lock();
                self.msg = None;
            }
            if ui.button("Change password").clicked() {
                self.changing_pw = !self.changing_pw;
                self.clear_fields();
            }
        });
        if let Some(imp) = &self.import {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(format!("Adding pictures: {} of {}", imp.done, imp.total));
            });
        }
        self.message(ui);
        if self.changing_pw {
            ui.allocate_ui(egui::vec2(360.0, 200.0), |ui| self.change_pw_ui(ui));
        }
    }

    fn albums(&self) -> Vec<String> {
        let mut a: Vec<String> = self
            .open
            .as_ref()
            .map(|o| {
                o.index
                    .photos
                    .iter()
                    .map(|p| p.album.as_str())
                    .filter(|a| !a.is_empty())
                    .collect::<std::collections::BTreeSet<&str>>()
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        // case-insensitive order, ties by exact text: equal names end up next to each other
        a.sort_by_cached_key(|x| (x.to_lowercase(), x.clone()));
        a
    }

    fn shown(&self) -> Vec<u64> {
        self.listed(self.album.as_deref())
    }

    /// Every picture, newest first, whatever album is picked.
    fn all_shown(&self) -> Vec<u64> {
        self.listed(None)
    }

    fn listed(&self, album: Option<&str>) -> Vec<u64> {
        let Some(o) = &self.open else { return Vec::new() };
        let mut v: Vec<&Photo> = o.index.photos.iter().filter(|p| album.is_none_or(|a| p.album == a)).collect();
        v.sort_by_key(|p| std::cmp::Reverse((p.added, p.id)));
        v.into_iter().map(|p| p.id).collect()
    }

    fn grid_ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        // the last picture left the album that is picked (moved or deleted): the filter would
        // name an album the list no longer has and show an empty grid
        if let Some(a) = &self.album
            && !a.is_empty()
            && !self.albums().contains(a)
        {
            self.album = None;
        }
        let shown = self.shown();
        self.toolbar(ui, &shown);
        ui.add_space(8.0);
        if shown.is_empty() {
            ui.label(
                RichText::new(if self.open.as_ref().is_some_and(|o| o.index.photos.is_empty()) {
                    "The safe is empty. + Add pictures or videos, or drop the files on this window."
                } else {
                    "No pictures in this album."
                })
                .color(theme::MUTED),
            );
            return;
        }
        let cell = 180.0;
        let gap = 8.0;
        let cols = ((ui.available_width() + gap) / (cell + gap)).floor().max(1.0) as usize;
        let rows = shown.len().div_ceil(cols);
        let mut budget = THUMBS_PER_FRAME;
        let mut open_id = None;
        let videos: HashMap<u64, u32> = self
            .open
            .as_ref()
            .map(|o| o.index.photos.iter().filter(|p| p.video).map(|p| (p.id, p.secs)).collect())
            .unwrap_or_default();
        self.grid_pass += 1;
        // each row takes cell + gap exactly (no item spacing inside): show_rows adds its
        // own item spacing to the height it is given, so take that off here
        let spacing = ui.spacing().item_spacing.y;
        egui::ScrollArea::vertical().id_salt("photo-grid").auto_shrink([false, false]).show_rows(
            ui,
            cell + gap - spacing,
            rows,
            |ui, range| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for r in range {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for &id in shown.iter().skip(r * cols).take(cols) {
                            let (rect, resp) = ui.allocate_exact_size(egui::vec2(cell, cell), egui::Sense::click());
                            let painter = ui.painter_at(rect);
                            painter.rect_filled(rect, 8.0, if resp.hovered() { theme::CARD_HOVER } else { theme::CARD });
                            match self.thumb(&ctx, id, &mut budget) {
                                Some(t) => {
                                    let s = t.size_vec2();
                                    let k = ((cell - 8.0) / s.x).min((cell - 8.0) / s.y);
                                    let r2 = egui::Rect::from_center_size(rect.center(), s * k);
                                    painter.image(t.id(), r2, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), egui::Color32::WHITE);
                                }
                                // a video ffmpeg could not get a frame of has no thumbnail
                                None if videos.contains_key(&id) && self.thumb_failed.contains(&id) => {}
                                None if self.thumb_failed.contains(&id) => {
                                    painter.text(rect.center(), egui::Align2::CENTER_CENTER, "cannot read", egui::FontId::proportional(13.0), theme::OVERDUE);
                                }
                                None => {
                                    ctx.request_repaint();
                                }
                            }
                            if let Some(&secs) = videos.get(&id) {
                                painter.circle_filled(rect.center(), 22.0, egui::Color32::from_black_alpha(160));
                                painter.text(rect.center() + egui::vec2(2.0, 0.0), egui::Align2::CENTER_CENTER, "▶", egui::FontId::proportional(22.0), egui::Color32::WHITE);
                                let tag = if secs > 0 { crate::timer::fmt(Duration::from_secs(secs.into())) } else { "video".to_owned() };
                                let at = rect.right_bottom() - egui::vec2(8.0, 8.0);
                                let galley = painter.layout_no_wrap(tag, egui::FontId::proportional(12.0), egui::Color32::WHITE);
                                let bg = egui::Rect::from_min_size(at - galley.size() - egui::vec2(4.0, 2.0), galley.size() + egui::vec2(8.0, 4.0));
                                painter.rect_filled(bg, 4.0, egui::Color32::from_black_alpha(170));
                                painter.galley(at - galley.size(), galley, egui::Color32::WHITE);
                            }
                            if resp.clicked() {
                                open_id = Some(id);
                            }
                        }
                    });
                    ui.add_space(gap);
                }
            },
        );
        if self.thumbs.len() > THUMBS_KEEP {
            let pass = self.grid_pass;
            self.thumb_used.retain(|_, p| *p == pass);
            let used = &self.thumb_used;
            self.thumbs.retain(|id, _| used.contains_key(id));
        }
        if let Some(id) = open_id {
            self.show_full(&ctx, id);
        }
    }

    fn viewer_ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let Some(id) = self.view else { return };
        // the picture's own album changed (Set) while a filter is on: it is no longer in
        // the filtered list, so step through all pictures instead of losing the arrows,
        // "N of M" and the next one after a delete
        let mut shown = self.shown();
        if !shown.contains(&id) {
            shown = self.all_shown();
        }
        let pos = shown.iter().position(|x| *x == id);
        let Some(photo) = self.open.as_ref().and_then(|o| o.index.photos.iter().find(|p| p.id == id)).cloned() else {
            self.view = None;
            return;
        };
        let mut go: Option<u64> = None;
        // arrows and Escape belong to the album field while it is being typed in
        let typing = ctx.egui_wants_keyboard_input();
        let mut back = !typing && ui.input(|i| i.key_pressed(EKey::Escape));
        if let Some(i) = pos
            && !typing
        {
            if ui.input(|x| x.key_pressed(EKey::ArrowLeft)) && i > 0 {
                go = Some(shown[i - 1]);
            }
            if ui.input(|x| x.key_pressed(EKey::ArrowRight)) && i + 1 < shown.len() {
                go = Some(shown[i + 1]);
            }
        }
        let mut delete = false;
        let mut set_album = false;
        ui.horizontal(|ui| {
            back |= ui.button("◀ All pictures").clicked();
            if let Some(i) = pos {
                if ui.add_enabled(i > 0, egui::Button::new("Previous")).clicked() {
                    go = Some(shown[i - 1]);
                }
                if ui.add_enabled(i + 1 < shown.len(), egui::Button::new("Next")).clicked() {
                    go = Some(shown[i + 1]);
                }
                ui.label(RichText::new(format!("{} of {}", i + 1, shown.len())).color(theme::MUTED));
            }
            ui.separator();
            // a private name (sealed in index.bin): not selectable, so no copy of it outlives the lock
            ui.add(egui::Label::new(RichText::new(&photo.name).strong()).selectable(false));
            let len = if photo.video && photo.secs > 0 { format!(" · {}", crate::timer::fmt(Duration::from_secs(photo.secs.into()))) } else { String::new() };
            let size = if photo.w > 0 { format!("{}×{} · ", photo.w, photo.h) } else { String::new() };
            ui.label(
                RichText::new(format!("{size}{:.1} MB{len}", photo.bytes as f64 / 1_048_576.0))
                    .color(theme::MUTED),
            );
        });
        ui.horizontal(|ui| {
            ui.label("album");
            let r = ui.add(egui::TextEdit::singleline(&mut self.album_edit).hint_text("none").desired_width(180.0));
            let albums = self.albums();
            if !albums.is_empty() {
                ui.menu_button("pick", |ui| {
                    for a in &albums {
                        if ui.button(a).clicked() {
                            self.album_edit = a.clone();
                            set_album = true;
                            ui.close();
                        }
                    }
                });
            }
            set_album |= ui.button("Set").clicked() || (r.lost_focus() && ui.input(|i| i.key_pressed(EKey::Enter)));
            ui.separator();
            if ui.add_enabled(self.export.is_none() && self.export_job.is_none(), egui::Button::new("Export")).clicked() {
                self.ask_export(&ctx, vec![id]);
            }
            if self.confirm_delete {
                ui.label("Delete this picture from the safe?");
                delete = ui.button(RichText::new("Yes, delete").color(theme::OVERDUE)).clicked();
                if ui.button("No").clicked() {
                    self.confirm_delete = false;
                }
            } else if ui.button("Delete").clicked() {
                self.confirm_delete = true;
            }
        });
        self.message(ui);
        ui.add_space(6.0);
        if photo.video {
            self.video_ui(ui, &photo);
        }
        let avail = ui.available_size();
        match &self.full {
            _ if photo.video => {}
            _ if self.full_failed.as_ref().is_some_and(|(f, _)| *f == id) => {
                let why = self.full_failed.as_ref().map(|(_, e)| e.as_str()).unwrap_or_default();
                ui.label(RichText::new(format!("Cannot show this picture: {why}")).color(theme::OVERDUE));
            }
            Some((fid, tex)) if *fid == id => {
                let s = tex.size_vec2();
                let k = (avail.x / s.x).min(avail.y / s.y).min(1.0);
                ui.vertical_centered(|ui| {
                    ui.add(egui::Image::from_texture(egui::load::SizedTexture::new(tex.id(), s * k)));
                });
            }
            _ => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Opening…");
                });
            }
        }
        if set_album {
            let a = self.album_edit.trim().to_owned();
            let mut before = None;
            if let Some(p) = self.open.as_mut().and_then(|o| o.index.photos.iter_mut().find(|p| p.id == id)) {
                before = Some(std::mem::replace(&mut p.album, a));
            }
            // a failed save puts back what the list on disk says, as a failed delete does
            if !self.save()
                && let Some(old) = before
                && let Some(p) = self.open.as_mut().and_then(|o| o.index.photos.iter_mut().find(|p| p.id == id))
            {
                p.album = old;
            }
        }
        if delete {
            let next = pos.and_then(|i| shown.get(i + 1).or_else(|| i.checked_sub(1).and_then(|j| shown.get(j)))).copied();
            let mut removed = None;
            if let Some(o) = &mut self.open
                && let Some(k) = o.index.photos.iter().position(|p| p.id == id)
            {
                removed = Some((k, o.index.photos.remove(k)));
            }
            if self.save() {
                if self.player.as_ref().is_some_and(|p| p.id == id) {
                    self.player = None;
                }
                // lint-allow(drop-call-result): cleanup after a failure that is reported; a missing file is fine
                let _ = std::fs::remove_file(img_path(&self.dir, id));
                // lint-allow(drop-call-result): cleanup after a failure that is reported; a missing file is fine
                let _ = std::fs::remove_file(thumb_path(&self.dir, id));
                self.thumbs.remove(&id);
                self.thumb_used.remove(&id);
                self.full = None;
                self.view = None;
                go = next;
            } else if let (Some((k, photo)), Some(o)) = (removed, &mut self.open) {
                // the list on disk still has it: keep the picture and its files
                o.index.photos.insert(k, photo);
            }
            self.confirm_delete = false;
        }
        if let Some(n) = go {
            self.show_full(&ctx, n);
        } else if back {
            self.view = None;
            self.full = None;
            self.full_failed = None;
            // the job is left to finish (`poll_jobs` throws its picture away, as `view` is
            // not that id), so a second decode cannot start beside it
            self.full_next = None;
        }
    }

    /// A player that has ended goes; one that failed says so.
    fn reap_player(&mut self) {
        if let Some(end) = self.player.as_mut().and_then(|p| p.ended()) {
            self.player = None;
            if let Err(why) = end {
                self.msg = Some((format!("The player stopped with an error ({why}): it may not play this video's format"), true));
            }
        }
    }

    /// A video in the viewer: its thumbnail and Play / Stop.
    fn video_ui(&mut self, ui: &mut egui::Ui, photo: &Photo) {
        let ctx = ui.ctx().clone();
        let id = photo.id;
        self.reap_player();
        let playing = self.player.as_ref().is_some_and(|p| p.id == id);
        ui.horizontal(|ui| {
            let name = videoplay::player_name();
            if playing {
                // a still mark: egui's spinner asks for a repaint at every frame, which
                // would redraw the whole dashboard at 60 fps for the length of the film
                ui.label("▶");
                ui.label(format!("Playing in {}. Close its window or press Stop when done.", name.unwrap_or("the player")));
                if ui.button("Stop").clicked() {
                    self.player = None;
                }
            } else {
                let hint = format!("Plays in {}, straight from the safe: nothing decrypted is written to disk", name.unwrap_or_default());
                if ui.add_enabled(name.is_some(), egui::Button::new(RichText::new("▶ Play").size(18.0))).on_hover_text(hint).on_disabled_hover_text("Install mpv or VLC to play videos").clicked()
                    && let Some(o) = &self.open
                {
                    // one video at a time
                    self.player = None;
                    let path = img_path(&self.dir, id);
                    match videoplay::play(id, &path, &o.master, &label_of(&path), &photo.name) {
                        Ok(p) => {
                            self.player = Some(p);
                            self.msg = None;
                        }
                        Err(e) => self.msg = Some((format!("Cannot play this video: {e}"), true)),
                    }
                }
            }
        });
        ui.label(
            RichText::new("While a video plays the safe stays unlocked; Lock stops the video.")
                .small()
                .color(theme::MUTED),
        );
        ui.add_space(6.0);
        let mut budget = 1;
        if let Some(t) = self.thumb(&ctx, id, &mut budget) {
            let s = t.size_vec2();
            let avail = ui.available_size();
            let k = (avail.x / s.x).min(avail.y / s.y).clamp(0.1, 2.0);
            ui.vertical_centered(|ui| {
                ui.add(egui::Image::from_texture(egui::load::SizedTexture::new(t.id(), s * k)));
            });
        }
    }

    fn change_pw_ui(&mut self, ui: &mut egui::Ui) {
        let mut go = false;
        let w = ui.available_width().min(280.0);
        egui::Frame::new().fill(theme::CARD).corner_radius(8).inner_margin(8).show(ui, |ui| {
            ui.label(RichText::new("Change the password of the photo safe").strong());
            for (buf, hint) in [
                (&mut self.pw, "current password"),
                (&mut self.pw2, "new password"),
                (&mut self.pw3, "new password again"),
            ] {
                ui.add(egui::TextEdit::singleline(&mut **buf).password(true).hint_text(hint).desired_width(w));
            }
            let busy = self.pw_job.is_some();
            ui.horizontal(|ui| {
                go = ui.add_enabled(!busy, egui::Button::new("Change")).clicked();
                if busy {
                    ui.spinner();
                } else if ui.button("Cancel").clicked() {
                    self.changing_pw = false;
                }
            });
        });
        if !self.changing_pw {
            self.clear_fields();
            return;
        }
        if !go {
            return;
        }
        // the quick checks first: no key derivation for new passwords that differ
        let early = if self.pw.is_empty() {
            Some("Type the current password".to_owned())
        } else if self.pw2.chars().count() < MIN_PASSWORD {
            Some(format!("Use at least {MIN_PASSWORD} characters"))
        } else if *self.pw2 != *self.pw3 {
            Some("The two new passwords differ".to_owned())
        } else {
            None
        };
        if let Some(e) = early {
            self.msg = Some((e, true));
        } else if let Some(o) = &self.open {
            // the safe is open, so it was converted when it was unlocked: its list says
            // whether every file is in the bound format
            let (dir, master, bound) = (self.dir.clone(), o.master.clone(), o.index.bound);
            let (old, new) = (Zeroizing::new((*self.pw).clone()), Zeroizing::new((*self.pw2).clone()));
            self.pw_job = Some(background(ui.ctx(), move || change_password(&dir, &old, &new, &master, bound)));
        }
        // the fields stay on a refusal: all cleared when it worked (the form closes then),
        // only the current one when it did not (see `poll_jobs`)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn counts_in_messages() {
        assert_eq!(items(0), "0 pictures");
        assert_eq!(items(1), "1 picture");
        assert_eq!(items(3), "3 pictures");
    }

    #[test]
    fn picked_paths_keep_their_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let got = paths_of(b"/a/caf\xe9.jpg\n/b/x y.png\n\n");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].as_os_str().as_bytes(), b"/a/caf\xe9.jpg");
        assert_eq!(got[1], PathBuf::from("/b/x y.png"));
    }

    #[test]
    fn a_linked_original_is_kept_and_said() {
        let base = std::env::temp_dir().join(format!("tempus-orig-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let real = base.join("real.jpg");
        std::fs::write(&real, b"x").unwrap();
        let link = base.join("link.jpg");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(remove_original(&link, Seen::of(&link).unwrap()).is_err());
        assert!(real.exists() && link.exists());
        // grown after it was read (a recording still being written): kept
        let seen = Seen::of(&real).unwrap();
        std::io::Write::write_all(&mut std::fs::OpenOptions::new().append(true).open(&real).unwrap(), b"more").unwrap();
        assert!(remove_original(&real, seen).is_err());
        assert!(real.exists());
        remove_original(&real, Seen::of(&real).unwrap()).unwrap();
        assert!(!real.exists());
        std::fs::remove_dir_all(&base).unwrap();
    }

    use super::*;
    use crate::crypt::seal_with;

    const FAST: Kdf = Kdf { m_kib: 64, t: 1, p: 1 };

    fn tmp() -> PathBuf {
        std::env::temp_dir().join(format!("tempus-photos-{}", uuid::Uuid::new_v4()))
    }

    fn png(path: &Path, w: u32, h: u32) {
        let img = image::RgbImage::from_fn(w, h, |x, y| image::Rgb([(x * 7) as u8, (y * 5) as u8, 90]));
        img.save(path).unwrap();
    }

    #[test]
    fn create_import_unlock_and_change_password() {
        let d = tmp();
        let (master, mut index) = create(&d, "photo-pass", FAST).unwrap();
        assert!(create(&d, "again", FAST).is_err(), "never over an existing safe");
        let src = d.join("pic.png");
        png(&src, 640, 400);
        let photo = import_one(&d, &master, 1, &src).unwrap();
        assert_eq!((photo.w, photo.h, photo.name.as_str()), (640, 400, "pic.png"));
        index.photos.push(photo);
        index.next_id = 2;
        save_index(&d, &master, &index).unwrap();
        // stored copies are not readable as pictures and hold no names
        let raw = std::fs::read(img_path(&d, 1)).unwrap();
        assert!(stream::is_stream(&raw) && image::load_from_memory(&raw).is_err());
        // padded: the size on disk is not the original's plus a fixed overhead
        let plain_len = std::fs::metadata(&src).unwrap().len();
        assert_eq!(raw.len() as u64, 36 + stream::padme(8 + plain_len) + 16 * stream::padme(8 + plain_len).div_ceil(stream::CHUNK as u64));
        assert!(!std::fs::read(index_path(&d)).unwrap().windows(7).any(|w| w == b"pic.png"));
        // open again: same bytes back
        assert_eq!(unlock(&d, "wrong-pass").unwrap_err(), OpenError::WrongPassword);
        let (m2, i2) = unlock(&d, "photo-pass").unwrap();
        assert_eq!(*m2, *master);
        assert_eq!(i2.photos.len(), 1);
        assert_eq!(read_sealed(&img_path(&d, 1), &m2, i2.bound).unwrap().as_slice(), std::fs::read(&src).unwrap());
        let thumb = image::load_from_memory(&read_sealed(&thumb_path(&d, 1), &m2, i2.bound).unwrap()).unwrap();
        assert_eq!(thumb.width(), THUMB);
        // a new password keeps the same master key, so the pictures stay readable
        write_header(&d, "new-password", &m2, FAST, true).unwrap();
        assert!(unlock(&d, "photo-pass").is_err());
        let (m3, _) = unlock(&d, "new-password").unwrap();
        assert_eq!(*m3, *master);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn not_a_picture_is_refused() {
        let d = tmp();
        std::fs::create_dir_all(&d).unwrap();
        let (master, _) = create(&d, "photo-pass", FAST).unwrap();
        let src = d.join("fake.jpg");
        std::fs::write(&src, b"not really").unwrap();
        assert!(import_one(&d, &master, 1, &src).is_err());
        assert!(!img_path(&d, 1).exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_failed_create_leaves_nothing_behind() {
        let d = tmp();
        // key settings Argon2 refuses: the header cannot be written
        assert!(create(&d, "photo-pass", Kdf { m_kib: 0, t: 1, p: 1 }).is_err());
        assert!(!index_path(&d).exists(), "no index.bin under a key nobody has");
        create(&d, "photo-pass", FAST).unwrap();
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A real 1 x 1 PNG whose header claims `w` x `h` pixels: the decoder learns the size
    /// at once and would only fail on the missing data after it had allocated for it.
    fn png_claiming(w: u32, h: u32) -> Vec<u8> {
        fn crc(data: &[u8]) -> u32 {
            let mut c = 0xFFFF_FFFFu32;
            for &b in data {
                c ^= u32::from(b);
                for _ in 0..8 {
                    c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
                }
            }
            !c
        }
        let mut out = Vec::new();
        image::RgbImage::new(1, 1).write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png).unwrap();
        // signature (8), IHDR length (4), "IHDR" (4), width (4), height (4), ..., crc at 29..33
        out[16..20].copy_from_slice(&w.to_be_bytes());
        out[20..24].copy_from_slice(&h.to_be_bytes());
        let c = crc(&out[12..29]);
        out[29..33].copy_from_slice(&c.to_be_bytes());
        out
    }

    #[test]
    fn a_picture_with_a_huge_size_is_refused_before_it_is_decoded() {
        let e = decode(&png_claiming(40_000, 40_000)).unwrap_err();
        assert!(e.contains("too large") && e.contains("pixels)"), "{e}");
        let e = decode(&png_claiming(100_000, 10)).unwrap_err();
        assert!(e.contains("too large") && e.contains("pixels)"), "{e}");
        // a normal size gets past the size check (and fails later: there is no image data)
        let e = decode(&png_claiming(4000, 3000)).unwrap_err();
        assert!(!e.contains("too large"), "{e}");
    }

    #[test]
    fn an_older_index_does_not_reuse_ids() {
        let d = tmp();
        let (master, mut index) = create(&d, "photo-pass", FAST).unwrap();
        let src = d.join("pic.png");
        png(&src, 40, 30);
        for id in 1..=3 {
            index.photos.push(import_one(&d, &master, id, &src).unwrap());
        }
        index.next_id = 4;
        save_index(&d, &master, &index).unwrap();
        // an older list put back from a backup
        save_index(&d, &master, &Index { next_id: 2, photos: Vec::new(), bound: true }).unwrap();
        let (_, back) = unlock(&d, "photo-pass").unwrap();
        assert_eq!(back.next_id, 4);
        std::fs::remove_file(index_path(&d)).unwrap();
        assert_eq!(unlock(&d, "photo-pass").unwrap().1.next_id, 4);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn files_are_bound_to_their_names() {
        let d = tmp();
        let (master, _) = create(&d, "photo-pass", FAST).unwrap();
        let src = d.join("pic.png");
        png(&src, 40, 30);
        import_one(&d, &master, 1, &src).unwrap();
        png(&src, 50, 30);
        import_one(&d, &master, 2, &src).unwrap();
        let one = std::fs::read(img_path(&d, 1)).unwrap();
        std::fs::write(img_path(&d, 2), &one).unwrap();
        assert!(read_sealed(&img_path(&d, 2), &master, true).is_err(), "a swapped picture must not open");
        std::fs::write(thumb_path(&d, 1), &one).unwrap();
        assert!(read_sealed(&thumb_path(&d, 1), &master, true).is_err());
        std::fs::write(index_path(&d), &one).unwrap();
        assert!(matches!(unlock(&d, "photo-pass"), Err(OpenError::Damaged(_))));
        // a converted safe refuses the old unbound format
        std::fs::write(img_path(&d, 3), seal_with(&master, b"old").unwrap()).unwrap();
        assert!(read_sealed(&img_path(&d, 3), &master, true).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_old_safe_is_converted_once_then_refuses_the_old_format() {
        let d = tmp();
        let (master, _) = create(&d, "photo-pass", FAST).unwrap();
        // the safe as an older Tempus left it: key, list and files unbound
        let index = br#"{"next_id":3,"photos":[{"id":1,"name":"a.jpg"},{"id":2,"name":"b.jpg"}]}"#;
        std::fs::write(index_path(&d), seal_with(&master, index).unwrap()).unwrap();
        std::fs::write(img_path(&d, 1), seal_with(&master, b"one").unwrap()).unwrap();
        std::fs::write(thumb_path(&d, 1), seal_with(&master, b"t1").unwrap()).unwrap();
        std::fs::write(img_path(&d, 2), seal_with(&master, b"two").unwrap()).unwrap();
        std::fs::write(d.join("note.txt"), b"not ours").unwrap();
        write_header(&d, "photo-pass", &master, FAST, false).unwrap();
        let (m, i) = unlock(&d, "photo-pass").unwrap();
        assert!(i.bound, "converted on unlock");
        assert_eq!(i.photos.len(), 2);
        for (p, want) in [(img_path(&d, 1), &b"one"[..]), (thumb_path(&d, 1), b"t1"), (img_path(&d, 2), b"two")] {
            let raw = std::fs::read(&p).unwrap();
            assert!(!is_v1(&raw), "{} rewritten", p.display());
            assert_eq!(read_sealed(&p, &m, true).unwrap().as_slice(), want);
        }
        assert!(!is_v1(&std::fs::read(index_path(&d)).unwrap()));
        assert_eq!(std::fs::read(d.join("note.txt")).unwrap(), b"not ours", "other files untouched");
        // an old picture put back later does not open any more
        std::fs::write(img_path(&d, 2), seal_with(&m, b"two").unwrap()).unwrap();
        assert!(read_sealed(&img_path(&d, 2), &m, true).is_err());
        // a hand-edited header cannot undo it: the key is wrapped bound
        let (_, again) = unlock(&d, "photo-pass").unwrap();
        assert!(again.bound);
        assert!(unlock(&d, "wrong-pass").is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_password_change_checks_the_current_one_and_keeps_the_key() {
        let d = tmp();
        let (master, _) = create(&d, "photo-pass", FAST).unwrap();
        assert_eq!(change_password(&d, "wrong-pass", "new-password", &master, true).as_deref(), Some("The current password is wrong"));
        let other = Zeroizing::new([9u8; 32]);
        assert!(change_password(&d, "photo-pass", "new-password", &other, true).unwrap().contains("not the one"));
        assert_eq!(change_password(&d, "photo-pass", "new-password", &master, true), None);
        assert!(unlock(&d, "photo-pass").is_err());
        let (m2, _) = unlock(&d, "new-password").unwrap();
        assert_eq!(*m2, *master, "the same key, wrapped anew");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_import_ending_while_an_unlock_runs_hands_its_list_over() {
        let ctx = egui::Context::default();
        let d = tmp();
        let (master, index) = create(&d, "photo-pass", FAST).unwrap();
        let src = d.join("pic.png");
        png(&src, 40, 30);
        let photo = import_one(&d, &master, 1, &src).unwrap();
        let mut ui = PhotosUi::with_dir(d.clone());
        ui.open = Some(Box::new(Opened { master, index }));
        let (tx, rx) = mpsc::channel();
        ui.import = Some(Import { rx, total: 1, done: 0, not_added: 0, failed: Vec::new(), remove_originals: false, album: None, kept: None, unsaved: false, left_out: 0 });
        ui.lock();
        // the unlock read the list before the picture was saved: an empty one
        let (utx, urx) = mpsc::channel();
        let stale = unlock(&d, "photo-pass").unwrap();
        assert!(stale.1.photos.is_empty());
        ui.unlocking = Some(urx);
        tx.send(ImportMsg::Done(photo, src.clone(), Seen::of(&src).unwrap())).unwrap();
        drop(tx);
        ui.poll_jobs(&ctx);
        assert!(ui.import.is_none() && ui.parked.is_some(), "the list waits for the unlock");
        utx.send(Ok(stale)).unwrap();
        ui.poll_jobs(&ctx);
        assert_eq!(ui.open.as_ref().unwrap().index.photos.len(), 1, "the newer list, not the one read before");
        assert!(ui.parked.is_none());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn locking_while_adding_hides_at_once_and_keeps_the_pictures() {
        let ctx = egui::Context::default();
        let d = tmp();
        let (master, index) = create(&d, "photo-pass", FAST).unwrap();
        let src = d.join("pic.png");
        png(&src, 40, 30);
        let photo = import_one(&d, &master, 1, &src).unwrap();
        let mut ui = PhotosUi::with_dir(d.clone());
        ui.open = Some(Box::new(Opened { master, index }));
        let (tx, rx) = mpsc::channel();
        ui.import = Some(Import {
            rx,
            total: 1,
            done: 0,
            not_added: 0,
            failed: Vec::new(),
            remove_originals: false,
            album: None,
            kept: None,
            unsaved: false,
            left_out: 0,
        });
        ui.lock();
        assert!(ui.open.is_none(), "the safe locks on screen at once");
        tx.send(ImportMsg::Done(photo, src.clone(), Seen::of(&src).unwrap())).unwrap();
        drop(tx);
        ui.poll_jobs(&ctx);
        assert!(ui.import.is_none() && ui.open.is_none(), "done: the kept key is gone too");
        let (_, back) = unlock(&d, "photo-pass").unwrap();
        assert_eq!(back.photos.len(), 1, "the picture added after the lock is in the list");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn long_names_are_cut_and_clear_pictures_get_no_black_patches() {
        let long = format!("{}.jpeg", "é".repeat(200));
        let c = clip_name(&long);
        assert!(c.len() <= 180 && c.ends_with(".jpeg"), "{}", c.len());
        assert_eq!(clip_name("a.jpg"), "a.jpg");
        // names FAT / exFAT refuse
        assert_eq!(clip_name("Screenshot 10:30:00.png"), "Screenshot 10_30_00.png");
        assert_eq!(clip_name(r#"img?w=200<a>|\"*.jpg"#), "img_w=200_a_____.jpg");
        let mut img = image::RgbaImage::new(2, 1);
        img.put_pixel(0, 0, image::Rgba([0, 0, 0, 0]));
        img.put_pixel(1, 0, image::Rgba([200, 100, 50, 255]));
        let flat = flatten_alpha(image::DynamicImage::ImageRgba8(img));
        assert_eq!(flat.get_pixel(0, 0).0, [40, 40, 40]);
        assert_eq!(flat.get_pixel(1, 0).0, [200, 100, 50]);
    }

    /// A 3-second test video made by ffmpeg (None where ffmpeg is not installed).
    fn sample_video(dir: &Path) -> Option<PathBuf> {
        let p = dir.join("clip -y.mp4"); // a name that would be an option to ffmpeg
        let ok = std::process::Command::new("ffmpeg").env_remove("TEMPUS_KEY_HEX")
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc=size=320x240:rate=10:duration=3", "-pix_fmt", "yuv420p", "-c:v", "mpeg4", "-y"])
            .arg(&p)
            .status()
            .is_ok_and(|s| s.success());
        ok.then_some(p)
    }

    #[test]
    fn a_video_goes_in_sealed_plays_from_the_safe_and_exports() {
        let d = tmp();
        let (master, mut index) = create(&d, "photo-pass", FAST).unwrap();
        let Some(src) = sample_video(&d) else {
            eprintln!("no ffmpeg: video test skipped");
            return;
        };
        let photo = import_one(&d, &master, 1, &src).unwrap();
        assert!(photo.video);
        assert_eq!((photo.w, photo.h, photo.secs), (320, 240, 3));
        let orig = std::fs::read(&src).unwrap();
        let raw = std::fs::read(img_path(&d, 1)).unwrap();
        assert!(stream::is_stream(&raw));
        assert!(!raw.windows(32).any(|w| w == &orig[orig.len() / 2..orig.len() / 2 + 32]), "no plain bytes on disk");
        // a thumbnail of a frame
        let t = image::load_from_memory(&read_sealed(&thumb_path(&d, 1), &master, true).unwrap()).unwrap();
        assert_eq!(t.width(), THUMB);
        index.photos.push(photo);
        index.next_id = 2;
        save_index(&d, &master, &index).unwrap();
        let (m2, i2) = unlock(&d, "photo-pass").unwrap();
        assert!(i2.photos[0].video, "kept in the list");
        // read in pieces, as the player does
        let mut r = stream::Reader::open(&img_path(&d, 1), &m2, &label("1.img")).unwrap();
        assert_eq!(r.len, orig.len() as u64);
        let mut buf = vec![0u8; 1000];
        let n = r.read_at(500, &mut buf).unwrap();
        assert_eq!(&buf[..n], &orig[500..500 + n]);
        // export: the original byte for byte
        let out = d.join("out");
        std::fs::create_dir_all(&out).unwrap();
        export_one(&img_path(&d, 1), &m2, true, &out.join("clip.mp4")).unwrap();
        assert_eq!(std::fs::read(out.join("clip.mp4")).unwrap(), orig);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_file_that_is_no_video_is_refused() {
        let d = tmp();
        std::fs::create_dir_all(&d).unwrap();
        if probe_video(Path::new("/nonexistent")).is_ok_and(|i| i.is_none()) {
            // lint-allow(test-cannot-fail): the test needs ffprobe; without it on the machine there is nothing to check
            return; // no ffprobe
        }
        let (master, _) = create(&d, "photo-pass", FAST).unwrap();
        let src = d.join("fake.mp4");
        std::fs::write(&src, b"not a video at all").unwrap();
        assert!(import_one(&d, &master, 1, &src).is_err());
        assert!(!img_path(&d, 1).exists() && !thumb_path(&d, 1).exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn old_single_block_pictures_still_open() {
        let d = tmp();
        let (master, _) = create(&d, "photo-pass", FAST).unwrap();
        write_sealed(&img_path(&d, 1), &master, b"old picture").unwrap();
        assert_eq!(read_sealed(&img_path(&d, 1), &master, true).unwrap().as_slice(), b"old picture");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn free_names() {
        let d = tmp();
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(free_name(&d, "a.jpg"), d.join("a.jpg"));
        std::fs::write(d.join("a.jpg"), b"x").unwrap();
        assert_eq!(free_name(&d, "a.jpg"), d.join("a (2).jpg"));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
