// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Sealed documents: private writing (a will, letters for later) behind a password of
//! their own, apart from the normal keyring encryption (neither the keyring's key nor
//! the recovery code opens them).
//!
//! `sealed/sealed.json` holds the Argon2id settings and a random master key wrapped with
//! the key from the password (a new password only rewrites that file). `sealed/docs.bin`
//! holds every document, XChaCha20-Poly1305 with the master key, bound to its name.
//! Nothing is written to disk unencrypted; text only leaves through Export, which says so.
//!
//! There is no way to get the documents back if the password is forgotten.

#![forbid(unsafe_code)]

use crate::crypt::{is_v1, open_bound, open_named, open_with, seal_named, seal_with};
use crate::store;
use crate::theme;
use crate::secure::{self, Kdf, DEFAULT_KDF, MIN_PASSWORD};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use eframe::egui::{self, Key as EKey, RichText};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};
use zeroize::{Zeroize, Zeroizing};

const FORMAT: &str = "planner-sealed-1";
/// Typing is saved this long after the last key.
const SAVE_AFTER: Duration = Duration::from_secs(1);

type MasterKey = Zeroizing<[u8; 32]>;

pub fn dir() -> PathBuf {
    store::data_dir().join("sealed")
}
fn header_path(d: &Path) -> PathBuf {
    d.join("sealed.json")
}
fn docs_path(d: &Path) -> PathBuf {
    d.join("docs.bin")
}

#[derive(Serialize, Deserialize)]
struct Header {
    format: String,
    m_kib: u32,
    t: u32,
    p: u32,
    salt: String,
    /// The master key, sealed with the password key.
    wrapped: String,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Zeroize)]
#[serde(default)]
pub struct Doc {
    pub id: u64,
    pub title: String,
    pub body: String,
    /// Unix seconds.
    pub created: i64,
    pub changed: i64,
}

#[derive(Serialize, Deserialize, Default, Debug, Zeroize)]
#[serde(default)]
pub struct Docs {
    pub next_id: u64,
    pub docs: Vec<Doc>,
}

// ------------------------------------------------------------------ storage

fn kdf_ok(h: &Header) -> bool {
    Kdf { m_kib: h.m_kib, t: h.t, p: h.p }.within_limits()
}

/// What the wrapped key in `sealed.json` is sealed to once `docs.bin` is in the
/// name-bound format: the password itself vouches for it, a hand-edited header cannot
/// bring the old format back.
const HEADER_LABEL: &str = "sealed/sealed.json";

/// `bound`: docs.bin is in the name-bound format (old-format files are refused from then on).
fn write_header(d: &Path, pw: &str, master: &[u8; 32], kdf: Kdf, bound: bool) -> io::Result<()> {
    let salt = secure::random::<16>()?;
    let pk = secure::derive(pw.as_bytes(), &salt, kdf)?;
    let wrapped = if bound { seal_named(&pk, HEADER_LABEL, master)? } else { seal_with(&pk, master)? };
    let h = Header {
        format: FORMAT.into(),
        m_kib: kdf.m_kib,
        t: kdf.t,
        p: kdf.p,
        salt: B64.encode(salt),
        wrapped: B64.encode(wrapped),
    };
    secure::write_private(&header_path(d), &serde_json::to_vec_pretty(&h).map_err(io::Error::other)?)
}

pub fn create(d: &Path, pw: &str, kdf: Kdf) -> io::Result<(MasterKey, Docs)> {
    if header_path(d).exists() {
        return Err(io::Error::other("sealed documents already exist"));
    }
    // the header is gone but the documents are not: a new key would overwrite them
    if docs_path(d).exists() {
        return Err(io::Error::other(
            "sealed/docs.bin is still there without its sealed.json: restore that file from a backup first",
        ));
    }
    std::fs::create_dir_all(d)?;
    let master = Zeroizing::new(secure::random::<32>()?);
    let docs = Docs { next_id: 1, docs: Vec::new() };
    // the header first: a crash after it leaves a set without docs.bin, which `unlock`
    // reads as empty (the other order would leave a docs.bin under a key nobody has)
    write_header(d, pw, &master, kdf, true)?;
    save_docs(d, &master, &docs)?;
    Ok((master, docs))
}

#[derive(Debug, PartialEq)]
pub enum OpenError {
    WrongPassword,
    Damaged(String),
}

/// The master key, whether the set is converted (`bound`), and its key settings.
fn master_key(d: &Path, pw: &str) -> Result<(MasterKey, bool, Kdf), OpenError> {
    let damaged = |s: String| OpenError::Damaged(s);
    let bytes = std::fs::read(header_path(d)).map_err(|e| damaged(e.to_string()))?;
    let h: Header = serde_json::from_slice(&bytes).map_err(|e| damaged(e.to_string()))?;
    if h.format != FORMAT || !kdf_ok(&h) {
        return Err(damaged("unknown format or key settings".into()));
    }
    let salt = B64.decode(&h.salt).map_err(|_| damaged("salt".into()))?;
    let wrapped = B64.decode(&h.wrapped).map_err(|_| damaged("key".into()))?;
    let pk = secure::derive(pw.as_bytes(), &salt, Kdf { m_kib: h.m_kib, t: h.t, p: h.p })
        .map_err(|e| damaged(e.to_string()))?;
    let bound = !is_v1(&wrapped);
    let m = if bound { open_bound(&pk, HEADER_LABEL, &wrapped) } else { open_with(&pk, &wrapped) }
        .map_err(|_| OpenError::WrongPassword)?;
    let master = Zeroizing::new(m.as_slice().try_into().map_err(|_| damaged("key length".into()))?);
    Ok((master, bound, Kdf { m_kib: h.m_kib, t: h.t, p: h.p }))
}

pub fn unlock(d: &Path, pw: &str) -> Result<(MasterKey, Docs), OpenError> {
    let (master, bound, kdf) = master_key(d, pw)?;
    let damaged = |s: String| OpenError::Damaged(s);
    let mut old = false;
    let docs = match std::fs::read(docs_path(d)) {
        Ok(b) => {
            old = is_v1(&b);
            let plain = if bound { open_bound(&master, DOCS_LABEL, &b) } else { open_named(&master, DOCS_LABEL, &b) }
                .map_err(|e| damaged(format!("documents: {e}")))?;
            crate::wipe::wiping(|| serde_json::from_slice(&plain)).map_err(|e| damaged(format!("documents: {e}")))?
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Docs { next_id: 1, docs: Vec::new() },
        Err(e) => return Err(damaged(e.to_string())),
    };
    // a set from before the name-bound format: docs.bin is rewritten in it once, then
    // the header says so and the old format is refused (an old docs.bin put back from
    // a backup must not open silently)
    if !bound && (!old || save_docs(d, &master, &docs).is_ok()) && let Err(e) = write_header(d, pw, &master, kdf, true) {
        eprintln!("tempus: could not mark the sealed documents as converted ({e})");
    }
    Ok((master, docs))
}

/// Rewrite an old-format docs.bin in the name-bound format. True when it is (or was
/// already) bound, or missing.
fn convert_docs(d: &Path, master: &[u8; 32]) -> bool {
    let b = match std::fs::read(docs_path(d)) {
        Ok(b) => b,
        Err(e) => return e.kind() == io::ErrorKind::NotFound,
    };
    if !is_v1(&b) {
        return true;
    }
    let Ok(plain) = open_with(master, &b) else { return false };
    crate::wipe::wiping(|| secure::write_private(&docs_path(d), &seal_named(master, DOCS_LABEL, &plain)?)).is_ok()
}

/// New password: checks the old one, then rewraps the same master key (an old set is
/// converted first, as on unlock). When `open` is given, the header on disk must hold
/// that same master key: a header swapped meanwhile (another set put back into the
/// folder) would be rewrapped under the new password while the open page keeps saving
/// `docs.bin` under its old key, and nothing would open any more.
pub fn change_password(d: &Path, old: &str, new: &str, kdf: Kdf, open: Option<&[u8; 32]>) -> Result<(), OpenError> {
    let (master, bound, old_kdf) = master_key(d, old)?;
    if open.is_some_and(|k| *k != *master) {
        return Err(OpenError::Damaged("the documents on disk are not the ones that are open; nothing was changed".into()));
    }
    let bound = bound || convert_docs(d, &master);
    // never weaker than the set was
    write_header(d, new, &master, kdf.at_least(old_kdf), bound).map_err(|e| OpenError::Damaged(e.to_string()))
}

/// What `docs.bin` is sealed to (a file sealed with the same key under another name
/// does not open as it).
const DOCS_LABEL: &str = "sealed/docs.bin";

pub fn save_docs(d: &Path, master: &[u8; 32], docs: &Docs) -> io::Result<()> {
    // the key file gone (the folder moved away by a sync or clean-up tool): writing would
    // make the folder again with docs.bin alone, which no password opens. Fail instead,
    // so the page veils and keeps the documents in memory until the folder is back.
    if !header_path(d).exists() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "the sealed folder or its key file is gone"));
    }
    let plain = store::to_json_private(docs)?;
    secure::write_private(&docs_path(d), &seal_named(master, DOCS_LABEL, &plain)?)
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The picked path byte for byte: a folder name that is not UTF-8 made a new folder
/// with a replacement character in its name (the photo safe does the same).
fn zenity(args: &[&str]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let out = crate::store::dialog(args).output().ok()?;
    let raw = out.stdout.strip_suffix(b"\n").unwrap_or(&out.stdout);
    (out.status.success() && !raw.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(raw)))
}

// ------------------------------------------------------------------ the page

struct Opened {
    master: MasterKey,
    docs: Docs,
}

/// Every decrypted word is wiped when the documents close (the key wipes itself).
impl Drop for Opened {
    fn drop(&mut self) {
        self.docs.zeroize();
    }
}

pub struct SealedUi {
    /// Text copied out of a document (Ctrl+C), wiped from the clipboard after 30 s.
    copies: crate::secure::CopyWipe,
    dir: PathBuf,
    open: Option<Box<Opened>>,
    pw: Zeroizing<String>,
    pw2: Zeroizing<String>,
    pw3: Zeroizing<String>,
    msg: Option<(String, bool)>,
    last_active: crate::boot::Boot,
    /// When the unlock field got its first character (see `boot::typed_left`).
    typed_since: Option<crate::boot::Boot>,
    /// Unsaved typing since this moment.
    dirty_since: Option<Instant>,
    changing_pw: bool,
    selected: Option<u64>,
    confirm_delete: bool,
    /// Export: the document and the file picker's answer.
    export: Option<(u64, Receiver<Option<PathBuf>>)>,
    /// Sealed on screen while the last typing could not be saved yet: the documents stay
    /// in memory (nothing lost) but are hidden behind the password until the save works.
    veiled: bool,
}

impl Default for SealedUi {
    fn default() -> Self {
        Self::with_dir(dir())
    }
}

impl SealedUi {
    pub fn with_dir(dir: PathBuf) -> Self {
        Self {
            dir,
            open: None,
            pw: crate::store::secret_field(),
            pw2: crate::store::secret_field(),
            pw3: crate::store::secret_field(),
            msg: None,
            copies: Default::default(),
            last_active: crate::boot::Boot::now(),
            typed_since: None,
            dirty_since: None,
            changing_pw: false,
            selected: None,
            confirm_delete: false,
            veiled: false,
            export: None,
        }
    }

    fn clear_fields(&mut self) {
        if !(self.pw.is_empty() && self.pw2.is_empty() && self.pw3.is_empty()) {
            crate::store::forget_typed_text();
        }
        self.pw.zeroize();
        self.pw2.zeroize();
        self.pw3.zeroize();
    }

    /// Save what was typed (if anything) now. False when that failed (retried later).
    pub fn save_if_dirty(&mut self) -> bool {
        if self.dirty_since.is_none() {
            return true;
        }
        if let Some(o) = &self.open {
            match save_docs(&self.dir, &o.master, &o.docs) {
                Ok(()) => {
                    self.dirty_since = None;
                    // a retry worked: the save error goes
                    if self.msg.as_ref().is_some_and(|(m, err)| *err && (m.starts_with("Saving failed") || m.contains("saving still failed"))) {
                        self.msg = None;
                    }
                }
                Err(e) => {
                    self.msg = Some((format!("Saving failed: {e} (still open, nothing lost yet)"), true));
                    // try again in a few seconds
                    self.dirty_since = Some(Instant::now() + Duration::from_secs(4));
                    return false;
                }
            }
        }
        true
    }

    /// Typing not on disk yet (not saved yet, or the save failed).
    pub fn dirty(&self) -> bool {
        self.open.is_some() && self.dirty_since.is_some()
    }

    /// Seal: save, then forget the key and every decrypted word, also the text fields'
    /// own copies. If the save fails the documents are hidden anyway (`veiled`) and kept
    /// in memory, so nothing typed is lost; sealed for good once a retry saves them.
    pub fn lock(&mut self, ctx: &egui::Context) {
        // text copied out of a document goes from the clipboard with the seal
        self.copies.wipe(ctx);
        if self.open.is_none() {
            return;
        }
        // veiled: retry only when due (streamer mode calls this every frame)
        if !self.veiled || self.dirty_since.is_some_and(|t| Instant::now() >= t) {
            self.save_if_dirty();
        }
        if let Some(o) = &self.open {
            // the fields' undo history holds plain copies of the text: wiped as it goes
            crate::wipe::wiping(|| {
                for d in &o.docs.docs {
                    for id in [title_id(d.id), body_id(d.id)] {
                        egui::text_edit::TextEditState::default().store(ctx, id);
                    }
                }
            });
        }
        if self.dirty_since.is_some() {
            if !self.veiled {
                self.veiled = true;
                self.export = None;
                self.changing_pw = false;
                self.confirm_delete = false;
                self.clear_fields();
                crate::store::forget_typed_text();
                self.msg = Some(("Sealed on screen, but saving failed: the last changes are kept in memory and saved as soon as it works".into(), true));
            }
            return;
        }
        self.veiled = false;
        crate::store::forget_typed_text();
        self.open = None; // zeroized on drop
        // "Exported to ~/…/My will.txt" must not stay on the sealed page (streamer
        // mode locks without a message of its own)
        self.msg = None;
        self.export = None;
        self.changing_pw = false;
        self.confirm_delete = false;
        self.selected = None;
        self.clear_fields();
    }

    /// A copied secret must not outlive Tempus in the clipboard.
    pub fn wipe_clipboard(&mut self, ctx: &egui::Context) {
        self.copies.wipe(ctx);
    }

    /// Lock after `minutes` without use; save typing after a short pause. Every frame.
    pub fn tick(&mut self, ctx: &egui::Context, minutes: u32) {
        self.copies.tick(ctx);
        // the locked page shows (sealed, or veiled after a failed save): a password typed
        // there but never sent is wiped after the lock time
        if self.open.is_none() || self.veiled {
            let limit = Duration::from_secs(u64::from(minutes.max(1)) * 60);
            let typed = !(self.pw.is_empty() && self.pw2.is_empty() && self.pw3.is_empty());
            match crate::boot::typed_left(&mut self.typed_since, typed, limit) {
                Some(left) if left.is_zero() => self.clear_fields(),
                Some(left) => ctx.request_repaint_after(left),
                None => {}
            }
            if self.open.is_none() {
                return;
            }
        } else {
            self.typed_since = None;
        }
        if self.veiled {
            // keep trying to save; seal for good when it works
            self.lock(ctx);
            if let Some(t) = self.dirty_since {
                ctx.request_repaint_after(t.saturating_duration_since(Instant::now()));
            } else {
                self.msg = Some(("Saved and sealed".into(), false));
            }
            return;
        }
        self.poll_export();
        if let Some(t) = self.dirty_since {
            let due = t + SAVE_AFTER;
            if Instant::now() >= due {
                self.save_if_dirty();
            } else {
                ctx.request_repaint_after(due - Instant::now());
            }
        }
        let limit = Duration::from_secs(u64::from(minutes.max(1)) * 60);
        if self.last_active.elapsed() >= limit {
            self.lock(ctx);
            if self.open.is_none() {
                self.msg = Some((format!("Sealed after {} min without use", minutes.max(1)), false));
            }
            return;
        }
        if crate::store::used_now(ctx, "sealed") {
            self.last_active = crate::boot::Boot::now();
        }
        ctx.request_repaint_after(limit.saturating_sub(self.last_active.elapsed()));
    }

    fn touch(&mut self) {
        self.dirty_since.get_or_insert_with(Instant::now);
    }

    fn message(&self, ui: &mut egui::Ui) {
        if let Some((m, err)) = &self.msg {
            ui.label(RichText::new(m).color(if *err { theme::OVERDUE } else { theme::MUTED }));
        }
    }

    fn poll_export(&mut self) {
        let Some((id, rx)) = &self.export else { return };
        let id = *id;
        let answer = match rx.try_recv() {
            Ok(a) => a,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => None,
        };
        self.export = None;
        let (Some(path), Some(o)) = (answer, &self.open) else { return };
        let Some(d) = o.docs.docs.iter().find(|d| d.id == id) else {
            // deleted while the file picker was open: said, else the pick just vanished
            self.msg = Some(("That document was deleted meanwhile: nothing was exported".into(), true));
            return;
        };
        // room up front: a growing buffer leaves unwiped pieces of the text behind
        let mut text = Zeroizing::new(String::with_capacity(d.title.len() + d.body.len() + 3));
        text.push_str(&d.title);
        text.push_str("\n\n");
        text.push_str(&d.body);
        if !text.ends_with('\n') {
            text.push('\n');
        }
        self.msg = Some(match secure::write_private(&path, text.as_bytes()) {
            Ok(()) => (format!("Exported to {}. That copy is NOT encrypted: delete it when done.", path.display()), false),
            Err(e) => (format!("Export failed: {e}"), true),
        });
    }

    fn ask_export(&mut self, ctx: &egui::Context, id: u64) {
        if self.export.is_some() {
            return;
        }
        // a neutral suggested name: zenity's command line is readable by every
        // process (ps, /proc/<pid>/cmdline), a sealed title must not be on it
        let name = Zeroizing::new("--filename=document.txt".to_owned());
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let a = zenity(&[
                "--file-selection",
                "--save",
                "--confirm-overwrite",
                "--title=Export as plain text (NOT encrypted)",
                &name,
            ]);
            let _ = tx.send(a);
            ctx.request_repaint();
        });
        self.export = Some((id, rx));
    }

    // ---------------------------------------------------------- drawing

    pub fn page_ui(&mut self, ui: &mut egui::Ui) {
        let before = ui.ctx().output(|o| o.commands.len());
        self.page_body(ui);
        self.copies.note(ui.ctx(), before);
    }

    fn page_body(&mut self, ui: &mut egui::Ui) {
        if self.open.is_none() || self.veiled {
            ui.vertical_centered(|ui| {
                ui.add_space(40.0);
                ui.label(RichText::new("🔒 Sealed documents").size(26.0).strong());
                ui.add_space(8.0);
                ui.allocate_ui(egui::vec2(400.0, 320.0), |ui| self.locked_ui(ui));
            });
            return;
        }
        self.toolbar(ui);
        ui.add_space(6.0);
        let h = ui.available_height();
        ui.horizontal_top(|ui| {
            ui.allocate_ui(egui::vec2(220.0, h), |ui| {
                ui.set_min_size(egui::vec2(220.0, h));
                self.list_ui(ui);
            });
            ui.separator();
            ui.vertical(|ui| self.editor_ui(ui));
        });
    }

    fn locked_ui(&mut self, ui: &mut egui::Ui) {
        let exists = header_path(&self.dir).exists();
        let w = ui.available_width().min(320.0);
        // veiled after a failed save, and the sealed folder is gone (often why the save
        // failed): "Create" here would replace the documents held in memory and wipe them
        if self.veiled && !exists {
            ui.label(
                RichText::new(
                    "The sealed documents could not be saved and their folder is gone. They are \
                     kept in memory, unseen, until it is back; nothing new can be made here meanwhile.",
                )
                .color(theme::OVERDUE),
            );
            return;
        }
        if exists {
            ui.label("These documents are sealed with a password of their own.");
            let r = ui.add(egui::TextEdit::singleline(&mut *self.pw).password(true).hint_text("password").desired_width(w));
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(EKey::Enter));
            // Enter on an empty field ended its focus and nothing took it back
            if enter && self.pw.is_empty() {
                r.request_focus();
            }
            if (ui.button("Unseal").clicked() || enter) && !self.pw.is_empty() {
                match unlock(&self.dir, &self.pw) {
                    // veiled: the password is right; show the documents in memory (newer
                    // than the ones on disk)
                    // ... but only if the set on disk is the one held in memory: another
                    // set restored meanwhile opens with its own password, and the retried
                    // save would then write these documents over it under the wrong key
                    Ok((m, mut docs)) if self.veiled && self.open.as_ref().is_some_and(|o| *m != *o.master) => {
                        docs.zeroize();
                        drop(m);
                        self.msg = Some((
                            "That password opens other sealed documents than the ones kept in memory; nothing was changed".into(),
                            true,
                        ));
                    }
                    Ok((_, mut docs)) if self.veiled => {
                        // the copy from disk is not needed: wipe it, do not just free it
                        docs.zeroize();
                        self.veiled = false;
                        self.last_active = crate::boot::Boot::now();
                        self.msg = Some(("Unsealed; saving still failed, retrying".into(), true));
                    }
                    Ok((master, docs)) => {
                        self.selected = docs.docs.first().map(|d| d.id);
                        self.open = Some(Box::new(Opened { master, docs }));
                        self.last_active = crate::boot::Boot::now();
                        self.msg = None;
                    }
                    Err(OpenError::WrongPassword) => {
                        self.msg = Some(("Wrong password".into(), true));
                        r.request_focus();
                    }
                    Err(OpenError::Damaged(e)) => {
                        self.msg = Some((format!("The documents cannot be read ({e}); they were left as they are"), true))
                    }
                }
                self.clear_fields();
            }
        } else {
            ui.label("Write private things here (a will, letters for later), sealed with a password of their own.");
            ui.label(
                RichText::new(
                    "They are sealed with this password alone, apart from the normal Tempus \
                     encryption: without it nobody can read them, not even with your keyring or \
                     recovery code. Forget it and the documents are gone.",
                )
                .small()
                .color(theme::MUTED),
            );
            let r1 = ui.add(
                egui::TextEdit::singleline(&mut *self.pw)
                    .password(true)
                    .hint_text(format!("new password (at least {MIN_PASSWORD})"))
                    .desired_width(w),
            );
            // always one line, so the field below does not jump while typing
            let (score, word) = secure::strength(&self.pw);
            let line = if self.pw.is_empty() { " ".to_owned() } else { format!("strength: {word}") };
            ui.label(RichText::new(line).small().color(if score >= 3 { theme::ENTRY } else { theme::FOLLOW }));
            let r = ui.add(egui::TextEdit::singleline(&mut *self.pw2).password(true).hint_text("the same again").desired_width(w));
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(EKey::Enter));
            // Enter in the first field goes on to the second, and a refused Enter leaves the
            // field that has to change under the cursor (it only dropped the focus)
            if r1.lost_focus() && ui.input(|i| i.key_pressed(EKey::Enter)) {
                r.request_focus();
            }
            if ui.button("Create the sealed folder").clicked() || enter {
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
                    match create(&self.dir, &self.pw, DEFAULT_KDF) {
                        Ok((master, docs)) => {
                            self.open = Some(Box::new(Opened { master, docs }));
                            self.last_active = crate::boot::Boot::now();
                            self.msg = Some(("Created. Start one with + New document.".into(), false));
                        }
                        Err(e) => self.msg = Some((format!("Could not create it: {e}"), true)),
                    }
                    self.clear_fields();
                }
            }
        }
        self.message(ui);
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            ui.label(RichText::new("🔓 Sealed documents").size(22.0).strong());
            ui.add_space(12.0);
            if ui.button(RichText::new("+ New document").color(theme::FOLLOW)).clicked()
                && let Some(o) = &mut self.open
            {
                // above every id there is (a file without next_id, or an older one, gave
                // a new document the id of an old one: it could never be opened)
                let id = o.docs.next_id.max(o.docs.docs.iter().map(|d| d.id.saturating_add(1)).max().unwrap_or(1)).max(1);
                o.docs.next_id = id.saturating_add(1);
                let t = now_secs();
                o.docs.docs.push(Doc { id, title: "Untitled".into(), body: String::new(), created: t, changed: t });
                self.selected = Some(id);
                self.confirm_delete = false;
                self.touch();
            }
            if ui
                .button(RichText::new("🔒 Seal now").strong())
                .on_hover_text("Save, then lock: the text is wiped from memory until the password is typed again")
                .clicked()
            {
                self.lock(&ctx);
                if self.open.is_none() {
                    self.msg = Some(("Sealed".into(), false));
                }
            }
            if ui.button("Change password").clicked() {
                self.changing_pw = !self.changing_pw;
                self.clear_fields();
            }
            let saved = if self.dirty_since.is_some() { "saving…" } else { "saved, encrypted" };
            ui.label(RichText::new(saved).small().color(theme::MUTED));
        });
        self.message(ui);
        if self.changing_pw {
            ui.allocate_ui(egui::vec2(360.0, 200.0), |ui| self.change_pw_ui(ui));
        }
    }

    fn change_pw_ui(&mut self, ui: &mut egui::Ui) {
        let w = 300.0;
        ui.add(egui::TextEdit::singleline(&mut *self.pw).password(true).hint_text("current password").desired_width(w));
        ui.add(
            egui::TextEdit::singleline(&mut *self.pw2)
                .password(true)
                .hint_text(format!("new password (at least {MIN_PASSWORD})"))
                .desired_width(w),
        );
        ui.add(egui::TextEdit::singleline(&mut *self.pw3).password(true).hint_text("new password again").desired_width(w));
        if ui.button("Set the new password").clicked() {
            if self.pw2.chars().count() < MIN_PASSWORD {
                self.msg = Some((format!("Use at least {MIN_PASSWORD} characters"), true));
            } else if *self.pw2 != *self.pw3 {
                self.msg = Some(("The two new passwords differ".into(), true));
            } else {
                // a refusal clears only what was wrong (all three fields went, and the new
                // password had to be typed twice again after a typo in the current one)
                self.msg = Some(match change_password(&self.dir, &self.pw, &self.pw2, DEFAULT_KDF, self.open.as_ref().map(|o| &*o.master)) {
                    Ok(()) => {
                        self.changing_pw = false;
                        self.clear_fields();
                        ("Password changed".into(), false)
                    }
                    Err(OpenError::WrongPassword) => {
                        self.pw.zeroize();
                        crate::store::forget_typed_text();
                        ("The current password is wrong".into(), true)
                    }
                    Err(OpenError::Damaged(e)) => (format!("Could not change it: {e}"), true),
                });
            }
        }
    }

    fn list_ui(&mut self, ui: &mut egui::Ui) {
        let Some(o) = &self.open else { return };
        if o.docs.docs.is_empty() {
            ui.label(RichText::new("No documents yet").color(theme::MUTED));
            return;
        }
        let mut pick = None;
        egui::ScrollArea::vertical().id_salt("sealed-list").auto_shrink([false, false]).show(ui, |ui| {
            for d in &o.docs.docs {
                let title = if d.title.trim().is_empty() { "Untitled" } else { d.title.as_str() };
                let changed = chrono::DateTime::from_timestamp(d.changed, 0)
                    .map(|t| t.with_timezone(&chrono::Local).format("%-d %b %Y %H:%M").to_string())
                    .unwrap_or_default();
                let r = ui.selectable_label(self.selected == Some(d.id), title).on_hover_text(format!("changed {changed}"));
                if r.clicked() {
                    pick = Some(d.id);
                }
            }
        });
        if let Some(id) = pick {
            self.selected = Some(id);
            self.confirm_delete = false;
        }
    }

    fn editor_ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let Some(id) = self.selected else {
            ui.label(RichText::new("Pick a document on the left, or start one with + New document.").color(theme::MUTED));
            return;
        };
        let Some(o) = &mut self.open else { return };
        let Some(pos) = o.docs.docs.iter().position(|d| d.id == id) else {
            self.selected = None;
            return;
        };
        let mut edited = false;
        let mut export = false;
        let mut delete = false;
        // the document text is plain here: every block freed while the fields are drawn
        // (the String growing as you type, the field's undo copies) is wiped, else each
        // keystroke left a freed copy of the whole text in the heap
        crate::wipe::wiping(|| {
            let d = &mut o.docs.docs[pos];
            ui.horizontal(|ui| {
                edited |= ui
                    .add(
                        egui::TextEdit::singleline(&mut d.title)
                            .id(title_id(id))
                            .font(egui::TextStyle::Heading)
                            .hint_text("title")
                            .desired_width((ui.available_width() - 230.0).max(120.0)),
                    )
                    .changed();
                if ui
                    .add_enabled(self.export.is_none(), egui::Button::new("Export as text…"))
                    .on_hover_text("Save a plain-text copy, for printing or copying by hand. That copy is NOT encrypted.")
                    .clicked()
                {
                    export = true;
                }
                if self.confirm_delete {
                    if ui.button(RichText::new("Delete for good").color(theme::OVERDUE)).clicked() {
                        delete = true;
                    }
                    if ui.button("Keep").clicked() {
                        self.confirm_delete = false;
                    }
                } else if ui.button("Delete").clicked() {
                    self.confirm_delete = true;
                }
            });
            let words = d.body.split_whitespace().count();
            ui.label(RichText::new(if words == 1 { "1 word".to_owned() } else { format!("{words} words") }).small().color(theme::MUTED));
            egui::ScrollArea::vertical().id_salt(("sealed-body", id)).auto_shrink([false, false]).show(ui, |ui| {
                edited |= ui
                    .add_sized(
                        ui.available_size(),
                        egui::TextEdit::multiline(&mut d.body)
                            .id(body_id(id))
                            .hint_text("Write here. It is saved encrypted as you type.")
                            .lock_focus(true),
                    )
                    .changed();
            });
            if edited {
                d.changed = now_secs();
            }
        });
        if delete {
            // Doc is not ZeroizeOnDrop: wipe the removed one by hand
            o.docs.docs.remove(pos).zeroize();
            egui::text_edit::TextEditState::default().store(&ctx, title_id(id));
            egui::text_edit::TextEditState::default().store(&ctx, body_id(id));
            self.selected = o.docs.docs.first().map(|d| d.id);
            self.confirm_delete = false;
            self.msg = Some(("Deleted".into(), false));
            edited = true;
        }
        if edited {
            self.touch();
        }
        if export {
            self.ask_export(&ctx, id);
        }
    }
}

// fixed ids (not salted by the parent), so `lock` can wipe these fields' own state
fn title_id(id: u64) -> egui::Id {
    egui::Id::unique(("sealed-title", id))
}
fn body_id(id: u64) -> egui::Id {
    egui::Id::unique(("sealed-body-text", id))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAST: Kdf = Kdf { m_kib: 64, t: 1, p: 1 };

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tempus-sealed-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn saving_into_a_folder_that_went_away_fails_instead_of_making_it_again() {
        let d = tmp("gone");
        let (master, docs) = create(&d, "correct horse", FAST).unwrap();
        std::fs::remove_dir_all(&d).unwrap();
        assert!(save_docs(&d, &master, &docs).is_err());
        assert!(!d.exists(), "a docs.bin without its key file was written");
    }

    #[test]
    fn create_save_unlock_round_trip() {
        let d = tmp("round");
        let (master, mut docs) = create(&d, "correct horse", FAST).unwrap();
        docs.docs.push(Doc { id: 1, title: "My will".into(), body: "Everything to the cat.".into(), created: 1, changed: 2 });
        docs.next_id = 2;
        save_docs(&d, &master, &docs).unwrap();
        // nothing readable on disk
        for f in ["sealed.json", "docs.bin"] {
            let raw = std::fs::read(d.join(f)).unwrap();
            assert!(!String::from_utf8_lossy(&raw).contains("cat"), "{f} leaks text");
            assert!(!String::from_utf8_lossy(&raw).contains("will"), "{f} leaks the title");
        }
        let (_, back) = unlock(&d, "correct horse").unwrap();
        assert_eq!(back.docs.len(), 1);
        assert_eq!(back.docs[0].body, "Everything to the cat.");
        assert_eq!(unlock(&d, "wrong horse").unwrap_err(), OpenError::WrongPassword);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn change_password_refuses_a_swapped_set() {
        let d = tmp("swapped");
        create(&d, "first password", FAST).unwrap();
        let other = [7u8; 32];
        assert!(matches!(
            change_password(&d, "first password", "second password", FAST, Some(&other)),
            Err(OpenError::Damaged(_))
        ));
        // nothing changed: the old password still opens it
        assert!(unlock(&d, "first password").is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn change_password_keeps_documents() {
        let d = tmp("pw");
        let (master, mut docs) = create(&d, "first password", FAST).unwrap();
        docs.docs.push(Doc { id: 1, title: "x".into(), body: "y".into(), ..Default::default() });
        save_docs(&d, &master, &docs).unwrap();
        assert_eq!(change_password(&d, "not it", "second password", FAST, None), Err(OpenError::WrongPassword));
        change_password(&d, "first password", "second password", FAST, None).unwrap();
        assert_eq!(unlock(&d, "first password").unwrap_err(), OpenError::WrongPassword);
        assert_eq!(unlock(&d, "second password").unwrap().1.docs[0].body, "y");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn documents_are_bound_to_their_name() {
        let d = tmp("bound");
        let (master, _) = create(&d, "correct horse", FAST).unwrap();
        let other = seal_named(&master, "photos/index.bin", br#"{"next_id":5,"docs":[]}"#).unwrap();
        std::fs::write(docs_path(&d), &other).unwrap();
        assert!(matches!(unlock(&d, "correct horse"), Err(OpenError::Damaged(_))));
        // a new set refuses the old unbound format
        let old = seal_with(&master, br#"{"next_id":7,"docs":[]}"#).unwrap();
        std::fs::write(docs_path(&d), &old).unwrap();
        assert!(matches!(unlock(&d, "correct horse"), Err(OpenError::Damaged(_))));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_old_set_is_converted_once_then_refuses_the_old_format() {
        let d = tmp("convert");
        let (master, _) = create(&d, "correct horse", FAST).unwrap();
        // as an older Tempus left it: key and documents unbound
        let old = seal_with(&master, br#"{"next_id":7,"docs":[]}"#).unwrap();
        std::fs::write(docs_path(&d), &old).unwrap();
        write_header(&d, "correct horse", &master, FAST, false).unwrap();
        let (m, docs) = unlock(&d, "correct horse").unwrap();
        assert_eq!(docs.next_id, 7);
        assert!(!is_v1(&std::fs::read(docs_path(&d)).unwrap()), "docs.bin rewritten");
        assert!(master_key(&d, "correct horse").unwrap().1, "header marked");
        assert_eq!(unlock(&d, "correct horse").unwrap().1.next_id, 7);
        // the old file put back no longer opens
        std::fs::write(docs_path(&d), &old).unwrap();
        assert!(matches!(unlock(&d, "correct horse"), Err(OpenError::Damaged(_))));
        drop(m);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_password_change_of_an_old_set_converts_it() {
        let d = tmp("convert-pw");
        let (master, _) = create(&d, "first password", FAST).unwrap();
        std::fs::write(docs_path(&d), seal_with(&master, br#"{"next_id":3,"docs":[]}"#).unwrap()).unwrap();
        write_header(&d, "first password", &master, FAST, false).unwrap();
        change_password(&d, "first password", "second password", FAST, None).unwrap();
        let (_, bound, _) = master_key(&d, "second password").unwrap();
        assert!(bound);
        assert_eq!(unlock(&d, "second password").unwrap().1.next_id, 3);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn create_refuses_to_overwrite() {
        let d = tmp("twice");
        create(&d, "password one", FAST).unwrap();
        assert!(create(&d, "password two", FAST).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_crash_after_the_header_leaves_an_empty_set() {
        // what a crash between the two writes of `create` leaves: the header only
        let d = tmp("crash");
        create(&d, "pw", FAST).unwrap();
        std::fs::remove_file(docs_path(&d)).unwrap();
        let (_, docs) = unlock(&d, "pw").unwrap();
        assert!(docs.docs.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }
}
