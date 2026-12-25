// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Sticky notes. Each note is its own small borderless window and its own process
//! (`tempus note <id>`), so notes stay up when the dashboard is closed and one note
//! can never break another. `tempus notes` (run at login) opens them all again.
//!
//! Position, size, colour and text are saved to `notes/<id>.json` while you work.
//! Window positions need X11 or XWayland: native Wayland does not let apps place windows.

#![forbid(unsafe_code)]

use crate::store::{self, Note};
use crate::theme;
use crate::x11;
use eframe::egui::{
    self, Color32, CornerRadius, Pos2, Rect, RichText, Sense, Stroke, Vec2, ViewportCommand,
};
use std::fs::{File, TryLockError};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A saved position moved back so that a corner of the note is still on the desktop
/// (`desk`: its width and height): at least 60 px across and 40 px down are in view.
pub(crate) fn keep_on_desktop(pos: [f32; 2], size: [f32; 2], desk: (i32, i32)) -> [f32; 2] {
    let (dw, dh) = (desk.0 as f32, desk.1 as f32);
    if !pos[0].is_finite() || !pos[1].is_finite() {
        return [60.0, 60.0];
    }
    let x = pos[0].clamp(60.0 - size[0].max(60.0), (dw - 60.0).max(0.0));
    let y = pos[1].clamp(0.0, (dh - 40.0).max(0.0));
    [x, y]
}

/// A window that no monitor shows enough of (a gap of the desktop between two monitors
/// of different sizes, a monitor moved or swapped since): moved onto the primary one.
/// The desktop's bounding box (see [`keep_on_desktop`]) counts such gaps as on screen.
pub(crate) fn keep_on_monitors(pos: [f32; 2], size: [f32; 2], mons: &[[f32; 4]]) -> [f32; 2] {
    let seen = |m: &[f32; 4]| {
        let w = (pos[0] + size[0]).min(m[0] + m[2]) - pos[0].max(m[0]);
        let h = (pos[1] + size[1]).min(m[1] + m[3]) - pos[1].max(m[1]);
        w >= size[0].min(60.0) && h >= size[1].min(40.0)
    };
    match mons.first() {
        Some(m) if !mons.iter().any(seen) => [
            pos[0].clamp(m[0], m[0] + (m[2] - size[0]).max(0.0)),
            pos[1].clamp(m[1], m[1] + (m[3] - size[1]).max(0.0)),
        ],
        _ => pos,
    }
}

/// [`keep_on_desktop`] and [`keep_on_monitors`] with what X11 tells now.
pub(crate) fn keep_on_screen(pos: [f32; 2], size: [f32; 2]) -> [f32; 2] {
    let p = crate::x11::desktop_points().map_or(pos, |d| keep_on_desktop(pos, size, d));
    crate::x11::monitors_points().map_or(p, |m| keep_on_monitors(p, size, &m))
}

/// Open one note window. `id == None` creates a new note (optionally at `at`).
pub fn run_note(id: Option<String>, at: Option<[f32; 2]>) -> eframe::Result {
    let explicit = id.is_some();
    let id = match id {
        Some(id) if store::valid_note_id(&id) => id,
        Some(id) => {
            eprintln!("tempus: invalid note id {id:?}");
            std::process::exit(2);
        }
        None => uuid::Uuid::new_v4().simple().to_string()[..12].to_owned(),
    };
    let dir = store::notes_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("tempus: cannot create {}: {e}", dir.display());
        std::process::exit(1);
    }
    wait_for_key();
    if !store::read_sticky_notes() {
        eprintln!("tempus: sticky notes are off (Settings → Sticky notes)");
        return Ok(());
    }
    // a short wait: the dashboard's one-time format upgrade holds each note's lock for
    // a moment, and a note started then (the login `tempus notes`) took that for
    // "already open" and stayed away until the next login
    let lock = match lock_note(&lock_path(&id), Duration::from_millis(1500)) {
        Some(l) => l,
        None => return Ok(()), // already open in another process
    };
    let path = store::note_path(&id);
    let mut note: Note = if path.exists() {
        store::load_json(&path)
    } else if explicit {
        // a note asked for by id is an existing one: it was deleted meanwhile (its
        // lock file goes with it), so do not bring it back empty
        eprintln!("tempus: note {id} does not exist");
        // the lock file this run made: the note file is gone, so nothing else needs it
        // lint-allow(drop-call-result): the lock file goes with the note; one left behind is taken over at the next start
        let _ = std::fs::remove_file(lock_path(&id));
        drop(lock);
        return Ok(());
    } else {
        Note::default()
    };
    note.id = id;
    note.hidden = false;
    if at.is_some() {
        note.pos = at;
    }
    if let Err(e) = store::save_json(&path, &note) {
        eprintln!("tempus: cannot save note: {e}");
    }

    let mut vp = egui::ViewportBuilder::default()
        .with_title("Sticky note")
        .with_app_id("tempus-note")
        .with_decorations(false)
        .with_taskbar(false)
        .with_inner_size(Vec2::from(note.size))
        // 200 wide: at 150 the header's icons (and the group mark) used all of it and
        // nothing was left to drag the note by
        .with_min_inner_size([200.0, 110.0])
        // see-through paper (Settings → Sticky notes opacity)
        .with_transparent(true)
        // shown in `logic` once the window properties are set
        .with_visible(false);
    if let Some(p) = note.pos {
        // a monitor that was unplugged since: the note would open where nothing shows it
        let p = keep_on_screen(p, note.size);
        vp = vp.with_position(Pos2::from(p));
    }
    if note.on_top {
        vp = vp.with_window_level(egui::WindowLevel::AlwaysOnTop);
    }
    let options = eframe::NativeOptions {
        viewport: vp,
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        "tempus-note",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(note_visuals(note.color));
            cc.egui_ctx.request_repaint();
            crate::quit::install(&cc.egui_ctx);
            crate::quit::watch_file(&cc.egui_ctx, &store::notes_dir(), HIDE_MARKER);
            let mut app = NoteApp::new(note, lock);
            app.focus_text = !explicit;
            Ok(Box::new(app))
        }),
    )
}

/// Notes start at login, maybe a moment before the keyring is ready (or, the very first
/// time, before the dashboard has made the key; notes never make it): try for a minute,
/// then give up quietly (nothing is read or written without the key).
pub fn wait_for_key() {
    for i in 0..20 {
        // `tempus quit` while this note still waits: nothing is open, nothing to save
        if crate::quit::requested() {
            std::process::exit(0);
        }
        match crate::crypt::init_existing() {
            Ok(()) => return,
            Err(e @ (crate::crypt::KeyError::Missing | crate::crypt::KeyError::WrongKey)) => {
                eprintln!("tempus: {e}; open the dashboard to use the recovery code");
                std::process::exit(1);
            }
            Err(e) if i == 19 => {
                eprintln!("tempus: {e}");
                std::process::exit(1);
            }
            Err(_) => std::thread::sleep(Duration::from_secs(3)),
        }
    }
}

/// The note's lock; `wait`: how long a lock held elsewhere is tried again.
fn lock_note(path: &Path, wait: Duration) -> Option<File> {
    let f = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)
        .ok()?;
    let until = Instant::now() + wait;
    loop {
        match f.try_lock() {
            Ok(()) => return Some(f),
            Err(TryLockError::WouldBlock) if Instant::now() < until => std::thread::sleep(Duration::from_millis(100)),
            Err(TryLockError::WouldBlock) => return None,
            // not opened: a second window on the same note (both save, the last wins and
            // the other's text is lost) is worse than a note that stays shut on a mount
            // without file locks
            Err(TryLockError::Error(e)) => {
                eprintln!("tempus: note lock failed ({e}); the note stays closed");
                return None;
            }
        }
    }
}

/// Open every saved note in its own process. `all` also opens hidden notes.
pub fn open_all(all: bool) -> usize {
    let mut n = 0;
    for note in store::list_notes() {
        // `tempus quit` meanwhile: no more launches (it may have looked before these)
        if crate::quit::requested() {
            break;
        }
        if note.hidden && !all {
            continue;
        }
        // already open (its window holds the lock): a new process would only find the
        // lock taken and exit, and "Opened N" would count it
        if is_open(&lock_path(&note.id)) {
            continue;
        }
        if spawn_self(&["note", &note.id]).is_ok() {
            n += 1;
        }
    }
    n
}

fn hide_marker() -> std::path::PathBuf {
    store::notes_dir().join(HIDE_MARKER)
}

fn hide_marker_time() -> Option<std::time::SystemTime> {
    // lint-allow(swallowed-error): no file yet has no time stamp; the next check looks again
    std::fs::metadata(hide_marker()).and_then(|m| m.modified()).ok()
}

const FADE: Duration = Duration::from_millis(200);
const HIDE_MARKER: &str = "hide-all";

/// Touch the marker every open note watches: each closes within a second or two, saved
/// first. `hidden` ("Hide notes") marks them hidden, so `tempus notes` leaves them
/// closed; without it (notes turned off) they come back when the notes are turned on.
/// Returns how many notes were open.
pub fn hide_all(hidden: bool) -> std::io::Result<usize> {
    // no note yet: no folder yet
    std::fs::create_dir_all(store::notes_dir())?;
    // new content every time, so the time stamp surely moves
    let kind = if hidden { "hide" } else { "close" };
    // whole or not at all: a note that looks between truncate and write read "" and hid
    store::write_atomic(&hide_marker(), format!("{kind} {:?}", std::time::SystemTime::now()).as_bytes())?;
    let open = store::list_notes()
        .iter()
        .filter(|n| is_open(&lock_path(&n.id)))
        .count();
    Ok(open)
}

fn lock_path(id: &str) -> std::path::PathBuf {
    store::notes_dir().join(format!("{id}.lock"))
}

/// Whether a note window holds this lock now. The file is not created; the test lock is
/// let go at once (the note's own process waits 1.5 s for it anyway).
fn is_open(lock: &Path) -> bool {
    File::options()
        .write(true)
        .open(lock)
        .is_ok_and(|f| matches!(f.try_lock(), Err(TryLockError::WouldBlock)))
}

/// Start `tempus <args>` detached from this process.
pub fn spawn_self(args: &[&str]) -> std::io::Result<()> {
    store::spawn_reaped(&mut self_cmd(args)?)
}

fn self_cmd(args: &[&str]) -> std::io::Result<Command> {
    // not `current_exe`: after a new install it ends in " (deleted)" and cannot be started
    let exe = crate::quit::exe_of("self")
        .filter(|p| p.exists())
        .ok_or_else(|| std::io::Error::other("cannot find the tempus program"))?;
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .process_group(0);
    if std::env::var_os("TEMPUS_WAYLAND").is_some() {
        cmd.arg("--wayland");
    }
    Ok(cmd)
}

fn note_visuals(color: usize) -> egui::Visuals {
    let (paper, header) = theme::NOTE_COLORS[color % theme::NOTE_COLORS.len()];
    let mut v = egui::Visuals::light();
    v.panel_fill = paper;
    v.window_fill = paper;
    v.extreme_bg_color = paper;
    v.override_text_color = Some(theme::NOTE_INK);
    v.selection.bg_fill = header;
    v.selection.stroke = Stroke::new(1.0, theme::NOTE_INK);
    v.text_cursor.stroke = Stroke::new(2.0, theme::NOTE_INK);
    v
}

struct NoteApp {
    note: Note,
    saved: Note,
    lock: Option<File>,
    dirty_since: Option<Instant>,
    frames: u64,
    applied_on_top: Option<bool>,
    shown: bool,
    /// A note made just now (`--new`): its text field takes the keyboard when the window
    /// is up. Otherwise the first keys went nowhere until a click.
    focus_text: bool,
    started: Instant,
    on_top_retries: usize,
    confirm_delete: bool,
    gone: bool,
    /// The last save failed: shown on the note; the first close is refused once.
    save_err: Option<String>,
    /// Other trouble (delete, new note, reopen): shown a while, without the close warning.
    info: Option<(String, Instant)>,
    close_warned: bool,
    /// Paper opacity, followed from planner.json while the note is open.
    opacity: f32,
    opacity_checked: Option<(Instant, Option<std::time::SystemTime>)>,
    /// This note's X11 window (for the group mark and group moves).
    xid: Option<u32>,
    /// When the note's workspace was last looked up (see `track_window`).
    workspace_checked: Option<Instant>,
    /// A Ctrl+drag of a grouped note: Tempus moves the whole group itself.
    group_move: Option<x11::GroupMove>,
    /// Reopened on the other workspace setting: the new process (its "exited" flag)
    /// and since when; this window waits hidden until the new one holds the note.
    reopening: Option<(u32, std::sync::Arc<std::sync::atomic::AtomicBool>, Instant)>,
    /// The "Hide notes" marker's time stamp when this note last looked (see `hide_all`).
    hide_seen: Option<std::time::SystemTime>,
    /// Fading in (false) or out before closing (true), since when.
    fade: Option<(bool, Instant)>,
}

impl NoteApp {
    fn new(note: Note, lock: File) -> Self {
        // the settings file's time first, then its opacity: a save by the dashboard in
        // between is then seen at the first check (it only took a baseline there, so a
        // note started together with the dashboard at login could keep an old opacity)
        // lint-allow(swallowed-error): no file yet has no time stamp; the next check looks again
        let settings_time = std::fs::metadata(store::tempus_file()).and_then(|m| m.modified()).ok();
        let opacity = store::read_note_opacity().unwrap_or(1.0);
        Self {
            saved: note.clone(),
            note,
            lock: Some(lock),
            dirty_since: None,
            frames: 0,
            focus_text: false,
            applied_on_top: None,
            shown: false,
            started: Instant::now(),
            on_top_retries: 0,
            confirm_delete: false,
            gone: false,
            save_err: None,
            info: None,
            close_warned: false,
            opacity,
            opacity_checked: Some((Instant::now(), settings_time)),
            xid: None,
            workspace_checked: None,
            group_move: None,
            reopening: None,
            hide_seen: hide_marker_time(),
            fade: Some((false, Instant::now())),
        }
    }

    /// Save (`hidden` marks the note hidden), then fade out and close.
    fn hide(&mut self, ctx: &egui::Context, hidden: bool) {
        if matches!(self.fade, Some((true, _))) {
            return;
        }
        self.note.hidden = hidden;
        if self.save_now() {
            // closed by `apply_fade` once faded out
            self.fade = Some((true, Instant::now()));
            ctx.request_repaint();
        } else {
            // hiding would lose the text: stay open, the message shows
            self.note.hidden = false;
        }
    }

    /// Fade the whole note in after it opens and out before a hide closes it.
    fn apply_fade(&mut self, ui: &mut egui::Ui) {
        let Some((out, since)) = self.fade else { return };
        let t = (since.elapsed().as_secs_f32() / FADE.as_secs_f32()).min(1.0);
        ui.multiply_opacity(if out { 1.0 - t } else { t });
        if t < 1.0 {
            ui.ctx().request_repaint();
        } else if out {
            ui.ctx().send_viewport_cmd(ViewportCommand::Close);
        } else {
            self.fade = None;
        }
    }

    /// The dashboard's "Hide notes" touched the marker since we last looked: hide.
    /// A stat per frame; `quit::watch_file` wakes every note at the same moment.
    fn follow_hide_all(&mut self, ctx: &egui::Context) {
        let now = hide_marker_time();
        if now != self.hide_seen {
            self.hide_seen = now;
            if now.is_some() && self.lock.is_some() {
                let close = std::fs::read_to_string(hide_marker()).is_ok_and(|s| s.starts_with("close"));
                self.hide(ctx, !close);
            }
        }
    }

    /// Follow the opacity setting: check planner.json's time stamp every second,
    /// read it only when it changed.
    fn follow_opacity(&mut self) {
        let now = Instant::now();
        if let Some((at, _)) = self.opacity_checked
            && now.duration_since(at) < Duration::from_secs(1)
        {
            return;
        }
        let mtime = std::fs::metadata(store::tempus_file())
            .and_then(|m| m.modified())
            // lint-allow(swallowed-error): no file yet has no time stamp; the next check looks again
            .ok();
        let seen = self.opacity_checked.map(|(_, m)| m);
        self.opacity_checked = Some((now, mtime));
        if seen.is_some() && seen != Some(mtime)
            && let Some(o) = store::read_note_opacity()
        {
            self.opacity = o;
        }
    }

    fn colors(&self) -> (Color32, Color32) {
        let (paper, header) = theme::NOTE_COLORS[self.note.color % theme::NOTE_COLORS.len()];
        let o = store::clamp_note_opacity(self.opacity);
        // header a bit more solid than the paper so the buttons stay easy to see
        (paper.gamma_multiply(o), header.gamma_multiply((o + 0.15).min(1.0)))
    }

    /// False when the note could not be written (the text is then only in this window).
    fn save_now(&mut self) -> bool {
        if self.gone {
            return true;
        }
        match store::save_json(&store::note_path(&self.note.id), &self.note) {
            Ok(()) => {
                self.saved = self.note.clone();
                self.dirty_since = None;
                self.save_err = None;
                self.close_warned = false;
                true
            }
            Err(e) => {
                eprintln!("tempus: saving note {} failed: {e}", self.note.id);
                self.save_err = Some(format!("Not saved: {e}"));
                // retry after a pause, not every frame
                self.dirty_since = Some(Instant::now() + Duration::from_secs(5));
                false
            }
        }
    }

    fn track_window(&mut self, ctx: &egui::Context) {
        let (outer, inner) = ctx.input(|i| (i.viewport().outer_rect, i.viewport().inner_rect));
        // the rects are in zoomed points; saved in window points, because the note's
        // Ctrl +/- zoom is not kept (else a zoomed note reopens smaller and elsewhere)
        let z = ctx.zoom_factor();
        if let Some(o) = outer {
            // XWayland can report (0,0) before the window is mapped; ignore the first frames.
            if self.frames > 3 {
                self.note.pos = Some([(o.min.x * z).round(), (o.min.y * z).round()]);
            }
        }
        if let Some(r) = inner
            && self.frames > 3
        {
            self.note.size = [(r.width() * z).round(), (r.height() * z).round()];
        }
        // the workspace of a note on one workspace, looked up now and then (a round
        // trip to the X server); a change is saved like a move
        if !self.note.all_workspaces
            && self.frames > 3
            && let Some(win) = self.xid
            && self.workspace_checked.is_none_or(|t| t.elapsed() > Duration::from_secs(5))
        {
            self.workspace_checked = Some(Instant::now());
            if let Some(n) = x11::desktop_of(win) {
                self.note.workspace = Some(n);
            }
        }
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        let (_, header_col) = self.colors();
        egui::Panel::top("note-header")
            .exact_size(30.0)
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(header_col)
                    .inner_margin(egui::Margin::symmetric(4, 2)),
            )
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    if self.confirm_delete {
                        ui.label(RichText::new("Delete note?").strong());
                        if ui.button("Yes").clicked() {
                            match std::fs::remove_file(store::note_path(&self.note.id)) {
                                // already gone is as good as deleted
                                Ok(()) => {}
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                                Err(e) => {
                                    // kept open and said: the note would come back at the
                                    // next `tempus notes`
                                    self.info = Some((format!("Not deleted: {e}"), Instant::now()));
                                    self.confirm_delete = false;
                                    return;
                                }
                            }
                            // its lock file too, while it is still held
                            // lint-allow(drop-call-result): the lock file goes with the note; one left behind is taken over at the next start
                            let _ = std::fs::remove_file(lock_path(&self.note.id));
                            self.gone = true;
                            ui.ctx().send_viewport_cmd(ViewportCommand::Close);
                        }
                        if ui.button("No").clicked() {
                            self.confirm_delete = false;
                        }
                        return;
                    }
                    if icon(ui, "+", "New sticky note").clicked() {
                        let at = self
                            .note
                            .pos
                            .map(|p| format!("{},{}", p[0] + 30.0, p[1] + 30.0));
                        let mut args = vec!["note", "--new"];
                        if let Some(a) = at.as_deref() {
                            args.extend(["--at", a]);
                        }
                        if let Err(e) = spawn_self(&args) {
                            self.info = Some((format!("Could not open a new note: {e}"), Instant::now()));
                        }
                    }
                    if icon(ui, "🎨", "Next colour").clicked() {
                        // (a hand-edited huge colour number must not overflow: overflow checks are on)
                        self.note.color = (self.note.color % theme::NOTE_COLORS.len() + 1) % theme::NOTE_COLORS.len();
                        ui.ctx().set_visuals(note_visuals(self.note.color));
                    }
                    let pin = if self.note.on_top { "📌" } else { "📍" };
                    let pin_tip = if self.note.on_top {
                        "Always on top: on"
                    } else {
                        "Always on top: off"
                    };
                    if icon(ui, pin, pin_tip).clicked() {
                        self.note.on_top = !self.note.on_top;
                        let level = if self.note.on_top {
                            egui::WindowLevel::AlwaysOnTop
                        } else {
                            egui::WindowLevel::Normal
                        };
                        ui.ctx()
                            .send_viewport_cmd(ViewportCommand::WindowLevel(level));
                        self.applied_on_top = Some(self.note.on_top);
                    }
                    let ws = if self.note.all_workspaces {
                        "⊞"
                    } else {
                        "▫"
                    };
                    let ws_tip = if self.note.all_workspaces {
                        "On all workspaces (click: only this one)"
                    } else {
                        "Only on this workspace (click: all workspaces)"
                    };
                    if icon(ui, ws, ws_tip).clicked() {
                        // GNOME only takes this setting when a window appears: reopen the note.
                        self.note.all_workspaces = !self.note.all_workspaces;
                        // "only this one": the workspace it is on now, not one saved long ago
                        self.note.workspace = None;
                        if self.save_now() {
                            self.lock = None;
                            match self_cmd(&["note", &self.note.id]).and_then(|mut c| store::spawn_watched(&mut c)) {
                                // hidden, not closed, until the new window has the note:
                                // one that dies first (no key, ...) would leave the note
                                // off screen (see `follow_reopen`)
                                Ok((pid, gone)) => {
                                    self.reopening = Some((pid, gone, Instant::now()));
                                    ui.ctx().send_viewport_cmd(ViewportCommand::Visible(false));
                                }
                                // no new window (the program was just replaced, ...)
                                Err(e) => self.reopen_failed(ui.ctx(), &e.to_string()),
                            }
                        } else {
                            // the new window would load the old file while this one stays
                            // open: keep this window and its lock, the message shows
                            self.note.all_workspaces = !self.note.all_workspaces;
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icon(ui, "🗑", "Delete this note").clicked() {
                            self.confirm_delete = true;
                        }
                        if self.note.grouped
                            && icon(ui, "🔗", "In the group (Ctrl+drag moves them all). Click: take it out").clicked()
                        {
                            self.set_grouped(false);
                        }
                        if icon(
                            ui,
                            "—",
                            "Hide (kept; “Show notes” in the dashboard brings it back)",
                        )
                        .clicked()
                        {
                            self.hide(ui.ctx(), /* hidden = */ true);
                        }
                        // the rest of the header is the drag handle
                        let rest = ui.available_rect_before_wrap();
                        let drag = ui.allocate_rect(rest, Sense::click_and_drag());
                        let ctrl = ui.input(|i| i.modifiers.command);
                        if drag.drag_started() {
                            if ctrl && self.note.grouped {
                                self.start_group_move(ui.ctx());
                            }
                            if self.group_move.is_none() {
                                ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
                            }
                        }
                        if drag.dragged() {
                            self.follow_group_move();
                        }
                        if drag.drag_stopped() {
                            self.follow_group_move();
                            self.group_move = None;
                        }
                        if drag.clicked() && ctrl {
                            self.set_grouped(!self.note.grouped);
                        }
                        drag.on_hover_cursor(egui::CursorIcon::Grab).on_hover_text(
                            "Drag: move · Ctrl+click: add to the group or take out · Ctrl+drag: move the whole group",
                        );
                    });
                });
            });
    }
}

impl NoteApp {
    /// The reopen did not happen: take the note back (lock, old setting) and show why.
    fn reopen_failed(&mut self, ctx: &egui::Context, why: &str) {
        self.reopening = None;
        // a moment's wait: whoever held it (the new window on its way out, the
        // dashboard's format upgrade) lets go soon
        match lock_note(&lock_path(&self.note.id), Duration::from_millis(1500)) {
            Some(l) => {
                self.lock = Some(l);
                self.note.all_workspaces = !self.note.all_workspaces;
                self.save_now();
                self.info = Some((format!("Could not reopen the note: {why}"), Instant::now()));
                // hidden meanwhile, so the window manager dropped its states (all
                // workspaces, on top): set them again before it shows, as at a start
                if let Some(win) = self.xid
                    && let Err(e) = x11::prepare_unmapped(win, self.note.on_top, self.note.all_workspaces, self.note.workspace)
                {
                    eprintln!("tempus: window setup failed: {e}");
                }
                self.applied_on_top = None;
                self.on_top_retries = 0;
                self.started = Instant::now();
                ctx.send_viewport_cmd(ViewportCommand::Visible(true));
            }
            // another window took the note meanwhile
            None => ctx.send_viewport_cmd(ViewportCommand::Close),
        }
    }

    /// While reopening: close once the new process has its window on screen (it took
    /// the note's lock before that); come back if it ended first, or after 20 s. Not
    /// on the lock alone: a new window can still fail after locking (no display, GL),
    /// and the lock can be held by someone else for a moment (the format upgrade).
    fn follow_reopen(&mut self, ctx: &egui::Context) {
        let Some((pid, gone, since)) = &self.reopening else { return };
        let (pid, gone, since) = (*pid, gone.load(std::sync::atomic::Ordering::SeqCst), *since);
        // a lock held elsewhere = the new window has it (a probe that gets it lets go at
        // once): the fallback where X cannot tell (a --wayland note is no X client)
        let lock_taken = || is_open(&lock_path(&self.note.id));
        let shown = !gone
            && if std::env::var_os("TEMPUS_WAYLAND").is_some() {
                lock_taken()
            } else {
                // lint-allow(result-to-default): no X connection: the lock file is the only other sign the note is open
                x11::pid_has_window(pid).unwrap_or_else(|_| lock_taken())
            };
        if shown {
            self.reopening = None;
            ctx.send_viewport_cmd(ViewportCommand::Close);
        } else if gone {
            self.reopen_failed(ctx, "the new window ended before it opened");
        } else if since.elapsed() >= Duration::from_secs(20) {
            self.reopen_failed(ctx, "the new window did not open in time");
        } else {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn set_grouped(&mut self, grouped: bool) {
        self.note.grouped = grouped;
        if let Some(win) = self.xid
            && let Err(e) = x11::set_grouped(win, grouped)
        {
            eprintln!("tempus: group mark failed: {e}");
        }
    }

    fn start_group_move(&mut self, ctx: &egui::Context) {
        let Some(win) = self.xid else { return };
        let press = ctx.input(|i| i.pointer.press_origin().map(|p| p.to_vec2() * i.pixels_per_point));
        let Some(press) = press else { return };
        match x11::GroupMove::start(win, (press.x.round() as i32, press.y.round() as i32)) {
            Ok(m) => self.group_move = Some(m),
            Err(e) => eprintln!("tempus: group move failed: {e}"),
        }
    }

    fn follow_group_move(&mut self) {
        if let Some(m) = &mut self.group_move
            && let Err(e) = m.follow()
        {
            eprintln!("tempus: group move failed: {e}");
            self.group_move = None;
        }
    }
}

const ON_TOP_RETRIES: [Duration; 4] = [
    Duration::from_millis(300),
    Duration::from_millis(1000),
    Duration::from_millis(2500),
    Duration::from_millis(5000),
];

fn icon(ui: &mut egui::Ui, s: &str, tip: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(s).size(15.0))
            .frame(false)
            .min_size(Vec2::new(22.0, 22.0)),
    )
    .on_hover_text(tip)
}

impl eframe::App for NoteApp {
    /// Clear to nothing: the panels paint the (maybe see-through) paper.
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }

    /// Runs while the window is still hidden: set its type and states as properties,
    /// then show it, so the window manager applies them from the start.
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // `tempus quit` or a stop signal: close the normal way, which saves first
        if crate::quit::requested() {
            // lock None: reopened, the new window owns the file now
            if self.lock.is_some() && self.note != self.saved {
                self.save_now();
            }
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        // here, not in `ui`: the window is hidden meanwhile
        self.follow_reopen(ctx);
        if self.shown {
            return;
        }
        self.shown = true;
        if let Some(win) = x11::window_id(frame) {
            self.xid = Some(win);
            match x11::prepare_unmapped(win, self.note.on_top, self.note.all_workspaces, self.note.workspace) {
                Ok(()) => {}
                Err(e) => eprintln!("tempus: window setup failed: {e}"),
            }
            if self.note.grouped
                && let Err(e) = x11::set_grouped(win, /* grouped = */ true)
            {
                eprintln!("tempus: group mark failed: {e}");
            }
        }
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // a close while `ui` did not run (stop signal, window hidden); not after a
        // reopen (lock None): the new window owns the note and its file
        if self.lock.is_some() && self.note != self.saved {
            self.save_now();
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.frames += 1;
        let ctx = ui.ctx().clone();
        self.follow_opacity();
        self.follow_hide_all(&ctx);
        self.apply_fade(ui);
        self.track_window(&ctx);

        // GNOME drops the ABOVE state set before the window appeared, and a request sent
        // while it is still appearing is lost too. Ask again through winit (its request
        // is the one GNOME takes) a few times during the first seconds.
        let age = self.started.elapsed();
        while self.on_top_retries < ON_TOP_RETRIES.len()
            && age >= ON_TOP_RETRIES[self.on_top_retries]
        {
            self.on_top_retries += 1;
            self.applied_on_top = None;
        }
        if let Some(next) = ON_TOP_RETRIES.get(self.on_top_retries) {
            ctx.request_repaint_after(next.saturating_sub(age));
        }
        if self.applied_on_top != Some(self.note.on_top) {
            self.applied_on_top = Some(self.note.on_top);
            if self.note.on_top {
                ctx.send_viewport_cmd(ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
            }
        }
        if self.frames < 5 {
            ctx.request_repaint_after(Duration::from_millis(50));
        }

        self.header(ui);

        let (paper, _header_col) = self.colors();
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(paper)
                    .inner_margin(egui::Margin::same(8)),
            )
            .show(ui, |ui| {
                if let Some(e) = &self.save_err {
                    ui.label(
                        RichText::new(format!("⚠ {e}. Close again to close anyway (the text is then lost)."))
                            .small()
                            .color(theme::OVERDUE),
                    );
                }
                // not a failed save: the text is safe, so no close warning, and it goes away
                if self.info.as_ref().is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(8)) {
                    self.info = None;
                }
                if let Some((m, at)) = &self.info {
                    ui.label(RichText::new(format!("⚠ {m}")).small().color(theme::OVERDUE));
                    ui.ctx().request_repaint_after(Duration::from_secs(8).saturating_sub(at.elapsed()));
                }
                // scrolls: text taller than the note ran past the bottom, the caret out of
                // sight, and a note taller than the screen could never be read in full
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    // the whole note at least (inside the scroll area, so the bar fits)
                    let size = ui.available_size();
                    let text = ui.add(
                        egui::TextEdit::multiline(&mut self.note.text)
                            .id_salt("note-text")
                            .frame(egui::Frame::NONE)
                            .font(egui::FontId::proportional(17.0))
                            .text_color(theme::NOTE_INK)
                            .hint_text("Write here…")
                            .lock_focus(true)
                            .desired_width(f32::INFINITY)
                            .min_size(size),
                    );
                    // asked for over the first frames: the window is hidden until its
                    // properties are set, and a request made while it is not up is lost
                    if self.focus_text {
                        text.request_focus();
                        if self.frames > 20 || text.has_focus() && self.frames > 6 {
                            self.focus_text = false;
                        }
                    }
                });
            });

        // resize grip, bottom-right corner
        let screen = ctx.content_rect();
        let grip = Rect::from_min_max(screen.max - Vec2::splat(18.0), screen.max);
        let resp = ui.interact(grip, egui::Id::unique("note-grip"), Sense::drag());
        let mut painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::unique("grip-layer"),
        ));
        // a layer painter does not take the ui's opacity: the frame and grip fade too
        painter.multiply_opacity(ui.opacity());
        let c = if resp.hovered() {
            theme::NOTE_INK
        } else {
            // the ink at half strength: a tint of the header colour vanishes on yellow paper
            theme::NOTE_INK.gamma_multiply(0.5)
        };
        for k in 0..3 {
            let o = 4.0 + k as f32 * 4.0;
            painter.line_segment(
                [
                    Pos2::new(grip.max.x - o, grip.max.y - 3.0),
                    Pos2::new(grip.max.x - 3.0, grip.max.y - o),
                ],
                Stroke::new(1.5, c),
            );
        }
        if resp.drag_started() {
            ctx.send_viewport_cmd(ViewportCommand::BeginResize(
                egui::ResizeDirection::SouthEast,
            ));
        }
        resp.on_hover_cursor(egui::CursorIcon::ResizeNwSe);
        // thin border so a note is visible on a same-coloured background; a grouped
        // note gets a thicker blue one
        let border = if self.note.grouped {
            Stroke::new(3.0, theme::NOTE_GROUP)
        } else {
            Stroke::new(1.0, Color32::from_black_alpha(60))
        };
        painter.rect_stroke(screen, CornerRadius::ZERO, border, egui::StrokeKind::Inside);

        // saving: debounce while typing / moving
        if ctx.input(|i| i.viewport().close_requested()) {
            // reopened on the other workspace setting: saved just before, and the new
            // window owns the note (and its lock) now; never keep this one open or write
            if self.lock.is_none() {
                return;
            }
            // a failed save keeps the window open once (the message says why); a second
            // close goes through
            if !self.save_now() && !self.close_warned {
                self.close_warned = true;
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            }
            return;
        }
        // without the lock another window owns the note: never write over its file
        if self.lock.is_some() && self.note != self.saved {
            let since = *self.dirty_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_millis(400) {
                self.save_now();
            } else {
                ctx.request_repaint_after(Duration::from_millis(450));
            }
        }
        // window moves happen outside egui; poll now and then so the position is kept
        ctx.request_repaint_after(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_held_note_lock_reads_as_open() {
        // a name of its own: the pid alone was reused by a later run after one that died
        // before it cleaned up
        let p = std::env::temp_dir().join(format!("tempus-open-{}-{}.lock", std::process::id(), uuid::Uuid::new_v4().simple()));
        assert!(!super::is_open(&p)); // no lock file: not open, and none is made
        assert!(!p.exists());
        let held = super::lock_note(&p, std::time::Duration::ZERO).unwrap();
        assert!(super::is_open(&p));
        drop(held);
        // a flock belongs to the open file description: another test of this process that
        // spawns a program (crypt, chat) in this very moment gives a child a copy of the
        // descriptor until its exec, and the lock then outlives the drop for a millisecond
        let t = std::time::Instant::now();
        while super::is_open(&p) && t.elapsed() < std::time::Duration::from_secs(2) {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!super::is_open(&p));
        std::fs::remove_file(&p).unwrap();
    }

    use super::{keep_on_desktop, keep_on_monitors};

    #[test]
    fn a_note_in_a_gap_between_monitors_goes_to_the_primary_one() {
        // 2560x1440 primary, 1920x1080 to its right: below 1080 on the right is no monitor
        let mons = [[0.0, 0.0, 2560.0, 1440.0], [2560.0, 0.0, 1920.0, 1080.0]];
        let size = [260.0, 240.0];
        assert_eq!(keep_on_monitors([3000.0, 1200.0], size, &mons), [2300.0, 1200.0]);
        // on the right monitor, or partly over its edge: left where it is
        assert_eq!(keep_on_monitors([3000.0, 500.0], size, &mons), [3000.0, 500.0]);
        assert_eq!(keep_on_monitors([3000.0, 1000.0], size, &mons), [3000.0, 1000.0]);
    }

    #[test]
    fn a_note_from_an_unplugged_monitor_comes_back() {
        let desk = (1920, 1080);
        // on the desktop: left alone
        assert_eq!(keep_on_desktop([100.0, 50.0], [260.0, 240.0], desk), [100.0, 50.0]);
        // far to the right (a second monitor that is gone): 60 px of it stay in view
        assert_eq!(keep_on_desktop([3000.0, 200.0], [260.0, 240.0], desk), [1860.0, 200.0]);
        // below the bottom and far to the left
        assert_eq!(keep_on_desktop([-900.0, 5000.0], [260.0, 240.0], desk), [-200.0, 1040.0]);
        // not a number
        assert_eq!(keep_on_desktop([f32::NAN, 1.0], [260.0, 240.0], desk), [60.0, 60.0]);
    }
}
