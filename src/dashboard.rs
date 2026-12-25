// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! The dashboard window: clock bar, calendar with day details, follow-ups and chat.

#![forbid(unsafe_code)]

use crate::calendar::{self, CalView, Calendar, DayIndex};
use crate::eds::{self, EdsCalendar};
use crate::layout::{self, Card, CardUi, Layout};
use crate::sky::{Background, Sky};
use crate::chat::Chat;
use crate::feeds::{self, Feed, Headline, Weather};
use crate::gpu::{self, Frozen};
use crate::notes;
use crate::schedule::{self, ScheduleUi};
use crate::store::{self, Entry, TempusData};
use crate::theme;
use crate::timer::Timer;
use chrono::{Datelike, Local, NaiveDate, Timelike};
use eframe::egui::{self, Key, RichText, ViewportCommand};
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

/// Socket a second `tempus` start uses to bring the running dashboard to the front.
fn socket_path() -> PathBuf {
    store::data_dir().join("dashboard.sock")
}

/// What the running dashboard said to a later start.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Raised {
    /// It is up and comes to the front.
    Shown,
    /// It is closing (saving its last changes): the lock is free in a moment.
    Closing,
    /// No answer: none runs, it is still starting, or it hangs.
    NoAnswer,
}

/// A later start's wish, kept for `logic`: show, and maybe go fullscreen or windowed.
const RAISE_NONE: u8 = 0;
const RAISE_SHOW: u8 = 1;
const RAISE_FULLSCREEN: u8 = 2;
const RAISE_WINDOWED: u8 = 3;

/// Shared with the socket thread.
pub struct Remote {
    raise: AtomicU8,
    /// Set once a close is accepted: later starts are told "closing", not "ok" (else
    /// they would leave, and then this window goes too, leaving none).
    closing: AtomicBool,
}

/// Ask the running dashboard to show itself; `fullscreen`: Some(true) for
/// `--fullscreen`, Some(false) for `--windowed`.
pub fn raise_running(fullscreen: Option<bool>) -> Raised {
    let Ok(mut s) = UnixStream::connect(socket_path()) else {
        return Raised::NoAnswer;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let msg: &[u8] = match fullscreen {
        None => b"show\n",
        Some(true) => b"show fullscreen\n",
        Some(false) => b"show windowed\n",
    };
    if s.write_all(msg).is_err() {
        return Raised::NoAnswer;
    }
    let mut buf = [0u8; 16];
    match s.read(&mut buf) {
        Ok(n) if buf[..n].starts_with(b"closing") => Raised::Closing,
        Ok(n) if n > 0 => Raised::Shown,
        _ => Raised::NoAnswer,
    }
}

/// Listen for "show" requests from later starts (we hold the dashboard lock, so a
/// socket file left behind by a crash is stale and can go).
fn listen(ctx: egui::Context, remote: Arc<Remote>) {
    let path = socket_path();
    // lint-allow(drop-call-result): a stale socket from a crash may be there or not; bind below reports a real failure
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("tempus: cannot listen on {}: {e}", path.display());
            return;
        }
    };
    // bind() makes the file by umask (0775), after the start-up owner-only pass
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
            eprintln!("tempus: cannot make {} owner-only: {e}", path.display());
        }
    }
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            // lint-allow(swallowed-error): a client that failed to connect has nothing to answer; the next one is served
            let Ok(mut c) = conn else { continue };
            let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 32];
            let n = match c.read(&mut buf) {
                Ok(n) if buf[..n].starts_with(b"show") => n,
                _ => continue,
            };
            let ask = match buf[..n].trim_ascii() {
                b"show fullscreen" => RAISE_FULLSCREEN,
                b"show windowed" => RAISE_WINDOWED,
                _ => RAISE_SHOW,
            };
            // handled in `logic`, which also runs while the window is minimised.
            // Stored first, `closing` read after: the close does the reverse (sets
            // `closing`, then looks at `raise`), so one of the two always sees the
            // other: this start hears "closing" and waits, or the close is called off.
            // a plain start must not wipe a fullscreen/windowed wish that is still waiting
            // for the next frame (`tempus --fullscreen`, then `tempus` at once)
            loop {
                let cur = remote.raise.load(Ordering::SeqCst);
                if ask == RAISE_SHOW && cur != RAISE_NONE {
                    break;
                }
                if remote.raise.compare_exchange(cur, ask, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                    break;
                }
            }
            ctx.request_repaint();
            // a stop signal (`tempus quit`, TERM) counts from the moment it came in,
            // not only once the next frame handles the close
            if remote.closing.load(Ordering::SeqCst) || crate::quit::requested() {
                // lint-allow(drop-call-result): the caller may have gone already; the command itself was handled
                let _ = c.write_all(b"closing\n");
                continue;
            }
            // lint-allow(drop-call-result): the caller may have gone already; the command itself was handled
            let _ = c.write_all(b"ok\n");
        }
    });
}

/// The weather feed's key: the picked spot is in it, so another town under the same
/// label fetches at once.
fn weather_key(city: &str, at: Option<(f64, f64)>) -> String {
    format!("{city}|{at:?}")
}

/// A temperature in whole degrees ("12°"); a figure the weather service left out (NaN) as "–".
fn deg(t: f32) -> String {
    if !t.is_finite() {
        return "–".into();
    }
    format!("{}°", t.round() as i32)
}

fn wind(v: f32) -> String {
    if v.is_finite() { format!("{v:.0} km/h") } else { "–".into() }
}

/// A number typed into a Settings field: "0,25", "0.25 %", "−1" (egui's own parser
/// takes only a decimal point).
fn typed_number(t: &str) -> Option<f64> {
    let n: String = t.chars().filter(|c| !c.is_whitespace() && *c != '%').collect();
    n.replace(',', ".").replace('−', "-").parse::<f64>().ok().filter(|v| v.is_finite())
}

pub fn run(
    windowed: bool,
    fullscreen: bool,
    lock: File,
    plugin: Option<crate::plugin::Factory>,
) -> eframe::Result {
    let mut data = TempusData::load();
    // a spot saved while a second monitor was connected: once it is gone the dashboard
    // would open where nothing shows it (saved in points; the window takes points × zoom)
    if let Some(p) = data.settings.dashboard_pos {
        let z = data.settings.zoom;
        let size = data.settings.dashboard_size.map_or([1500.0, 950.0], |[w, h]| [w * z, h * z]);
        // (also off a gap between two monitors of different sizes)
        let q = crate::notes::keep_on_screen([p[0] * z, p[1] * z], size);
        data.settings.dashboard_pos = Some([q[0] / z, q[1] / z]);
    }
    let s = &data.settings;
    let mut vp = egui::ViewportBuilder::default()
        .with_title("Tempus")
        .with_app_id("tempus")
        // no title bar from the window manager: the top bar is the title bar, so the
        // sky runs to the top edge of the window
        .with_decorations(false)
        .with_min_inner_size([900.0, 600.0])
        // saved in zoomed points (what the viewport reports); the window opens before
        // the zoom is set, so scale back, else it shrinks by the zoom on every start
        .with_inner_size(match s.dashboard_size {
            Some([w, h]) => [w * s.zoom, h * s.zoom],
            None => [1500.0, 950.0],
        });
    if let Some(p) = s.dashboard_pos {
        vp = vp.with_position([p[0] * s.zoom, p[1] * s.zoom]);
    }
    let options = eframe::NativeOptions {
        viewport: vp,
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        "tempus",
        options,
        Box::new(move |cc| {
            theme::apply_dashboard(&cc.egui_ctx);
            cc.egui_ctx.set_zoom_factor(data.settings.zoom);
            let raise = Arc::new(Remote { raise: AtomicU8::new(RAISE_NONE), closing: AtomicBool::new(false) });
            listen(cc.egui_ctx.clone(), raise.clone());
            // after a suspend: locks that ran out during sleep close, the clock catches up
            let wake = cc.egui_ctx.clone();
            crate::boot::on_resume(move || wake.request_repaint());
            crate::quit::install(&cc.egui_ctx);
            let sky = Sky::new(cc.gl.as_deref());
            Ok(Box::new(Dashboard::new(
                data, windowed, fullscreen, lock, raise, sky, plugin,
            )))
        }),
    )
}

#[derive(Default)]
struct EntryForm {
    time: String,
    title: String,
    notes: String,
}

/// What fills the space under the top bar.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    Cards,
    /// The plugin's page.
    Plugin,
    Photos,
    Sealed,
    /// The Bitcoin portfolio (not in streamer mode).
    Trades,
}

/// Settings → Card locks: the card whose password is being set or removed.
struct LockEdit {
    card: Card,
    /// true = removing the lock (asks for its password), false = setting one.
    remove: bool,
    pw: zeroize::Zeroizing<String>,
    pw2: zeroize::Zeroizing<String>,
}

/// See `Dashboard::index_key`.
type IndexKey = (u64, Option<crate::boot::Boot>, NaiveDate, bool, bool);

pub struct Dashboard {
    data: TempusData,
    /// Hash of planner.json as last saved by this window (None: save next time).
    data_saved: Option<[u8; 32]>,
    cal: Calendar,
    sched: ScheduleUi,
    chat: Chat,
    _lock: File,
    raise: Arc<Remote>,
    /// When a later start's raise was last handled (a close right after is called off).
    raised_at: Option<Instant>,
    timer: Timer,
    sky: Sky,
    /// Whether the moving sky stands still (pause button, busy GPU).
    gov: gpu::Watch,
    news: Feed<Vec<Headline>>,
    weather: Feed<Weather>,
    eds: Feed<Vec<EdsCalendar>>,
    eds_cals: Vec<EdsCalendar>,
    /// When the shown `eds_cals` were fetched (copied only when a new fetch lands).
    eds_seen: Option<crate::boot::Boot>,
    /// Bumped on every change to the data, so the day index is rebuilt only then.
    rev: u64,
    /// What the current day index was built from: data revision, EDS fetch, today, and
    /// which of Day / Follow-ups are locked shut (their titles left out).
    index_key: Option<IndexKey>,
    /// Text field for the weather city while it is being changed.
    city_edit: Option<String>,
    /// Towns matching the text field, to pick from.
    places: Feed<Vec<feeds::GeoPlace>>,
    /// Last key press in the town field: the search waits for a pause in the typing.
    city_typed: Option<crate::boot::Boot>,
    /// Where the cards are (taken out while it is being drawn).
    layout: Layout,
    layout_dirty: bool,
    today: NaiveDate,
    index: DayIndex,
    dirty_since: Option<Instant>,
    /// Saves that failed in a row (for the retry delay).
    save_failures: u32,
    /// When a close was held back because saving failed.
    close_warned: Option<Instant>,
    /// A widget (a text field) had keyboard focus at the end of the last frame: egui
    /// takes focus away at the start of the frame an Escape arrives in, so `keys` could
    /// not tell that this Escape was meant for the field.
    focused_last_frame: bool,
    /// The plugin's `on_start` ran (before any other plugin hook, see `logic`).
    plugin_started: bool,
    frames: u64,
    start_fullscreen: bool,
    start_maximized: bool,
    form: EntryForm,
    editing: Option<u64>,
    edit_date: String,
    /// The open entry's title when its editor opened: put back if it is closed blank.
    edit_title: String,
    /// The Day entry whose bin was clicked once: a second click ("Delete") removes it.
    confirm_entry_delete: Option<u64>,
    show_settings: bool,
    /// Settings → Encryption: recovery code on screen.
    show_recovery: bool,
    status: Option<(String, Instant)>,
    /// The plugin's card and page, when the binary has one.
    plugin: Option<Box<dyn crate::plugin::Plugin>>,
    photos: crate::photos::PhotosUi,
    sealed: crate::sealed::SealedUi,
    /// BTC price and the trade log.
    trades: crate::trades::TradesUi,
    /// Locked cards opened with their password (closed again after the lock time).
    unlocked: std::collections::HashSet<Card>,
    /// Password typed on a locked card.
    unlock_pw: std::collections::HashMap<Card, zeroize::Zeroizing<String>>,
    /// When a card-lock field got its first character (see `boot::typed_left`).
    unlock_typed: Option<crate::boot::Boot>,
    unlock_msg: Option<(Card, String)>,
    cards_active: crate::boot::Boot,
    lock_edit: Option<LockEdit>,
    lock_msg: Option<(String, bool)>,
    page: Page,
    /// Zoom picked on the slider, applied when the slider is let go (applying it while
    /// dragging rescales the slider under the pointer and makes it jump).
    zoom_edit: Option<f32>,
    /// Bottom edge of the top bar in the last frame: the strip that moves the window.
    top_h: f32,
}

/// The three window buttons in the top bar.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WinButton {
    Minimize,
    Maximize,
    Restore,
    Close,
}

/// A window button with a painted glyph (the bundled fonts lack these symbols).
fn win_button(ui: &mut egui::Ui, kind: WinButton) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(34.0, 28.0), egui::Sense::click());
    let hot = resp.hovered();
    if hot {
        let fill = if kind == WinButton::Close {
            egui::Color32::from_rgb(200, 60, 70)
        } else {
            ui.visuals().widgets.hovered.weak_bg_fill
        };
        ui.painter().rect_filled(rect, 8.0, fill);
    }
    let ink = if hot { egui::Color32::WHITE } else { theme::TEXT };
    let pen = egui::Stroke::new(1.5, ink);
    let c = rect.center();
    let r = 5.0;
    let p = ui.painter();
    match kind {
        WinButton::Minimize => {
            p.line_segment([c + egui::vec2(-r, r), c + egui::vec2(r, r)], pen);
        }
        WinButton::Maximize => {
            p.rect_stroke(
                egui::Rect::from_center_size(c, egui::vec2(2.0 * r, 2.0 * r)),
                2.0,
                pen,
                egui::StrokeKind::Inside,
            );
        }
        WinButton::Restore => {
            let back = egui::Rect::from_center_size(c + egui::vec2(1.5, -1.5), egui::vec2(8.0, 8.0));
            let front = egui::Rect::from_center_size(c + egui::vec2(-1.5, 1.5), egui::vec2(8.0, 8.0));
            p.line_segment([back.left_top(), back.right_top()], pen);
            p.line_segment([back.right_top(), back.right_bottom()], pen);
            p.rect_stroke(front, 1.5, pen, egui::StrokeKind::Inside);
        }
        WinButton::Close => {
            p.line_segment([c + egui::vec2(-r, -r), c + egui::vec2(r, r)], pen);
            p.line_segment([c + egui::vec2(-r, r), c + egui::vec2(r, -r)], pen);
        }
    }
    resp
}

impl Dashboard {
    fn plugin_unsaved(&self) -> bool {
        self.plugin.as_ref().is_some_and(|p| p.has_unsaved())
    }

    fn new(
        data: TempusData,
        windowed: bool,
        fullscreen: bool,
        lock: File,
        raise: Arc<Remote>,
        sky: Sky,
        plugin: Option<crate::plugin::Factory>,
    ) -> Self {
        let today = Local::now().date_naive();
        let trades_card = data.settings.trades_card;
        let start_fullscreen = fullscreen || (data.settings.fullscreen && !windowed);
        let start_maximized = data.settings.maximized && !start_fullscreen;
        Self {
            data,
            cal: Calendar::new(today),
            sched: ScheduleUi::default(),
            chat: Chat::load(),
            _lock: lock,
            raise,
            raised_at: None,
            timer: crate::timer::load(),
            sky,
            gov: gpu::Watch::default(),
            top_h: 0.0,
            news: Feed::default(),
            weather: Feed::default(),
            eds: Feed::default(),
            eds_cals: Vec::new(),
            eds_seen: None,
            rev: 0,
            index_key: None,
            city_edit: None,
            places: Feed::default(),
            city_typed: None,
            layout: layout::load(trades_card),
            layout_dirty: false,
            data_saved: None,
            today,
            index: DayIndex::default(),
            dirty_since: None,
            save_failures: 0,
            close_warned: None,
            focused_last_frame: false,
            plugin_started: false,
            frames: 0,
            start_fullscreen,
            start_maximized,
            form: EntryForm::default(),
            editing: None,
            edit_date: String::new(),
            edit_title: String::new(),
            confirm_entry_delete: None,
            show_settings: false,
            show_recovery: false,
            status: None,
            plugin: plugin.map(|make| make()),
            photos: crate::photos::PhotosUi::default(),
            sealed: crate::sealed::SealedUi::default(),
            trades: crate::trades::TradesUi::load(),
            unlocked: Default::default(),
            unlock_pw: Default::default(),
            unlock_typed: None,
            unlock_msg: None,
            cards_active: crate::boot::Boot::now(),
            lock_edit: None,
            lock_msg: None,
            page: Page::Cards,
            zoom_edit: None,
        }
    }

    /// The Trades card has no lock, or it was opened with its password.
    fn trades_open(&self) -> bool {
        !self.is_locked(Card::Trades) || self.unlocked.contains(&Card::Trades)
    }

    /// The day index, rebuilt only when the data, the EDS calendars or the day changed.
    fn index_key(&self) -> IndexKey {
        (self.rev, self.eds_seen, self.today, self.closed(Card::Day), self.closed(Card::FollowUps))
    }

    fn rebuild_index(&mut self) {
        let key = self.index_key();
        if self.index_key != Some(key) {
            let hide = calendar::Hide { entries: key.3, followups: key.4 };
            self.index = calendar::build_index(&self.data, &self.eds_cals, hide);
            self.index_key = Some(key);
        }
    }

    /// A card with a lock that is not opened: its contents stay off the other cards too.
    fn closed(&self, card: Card) -> bool {
        self.is_locked(card) && !self.unlocked.contains(&card)
    }

    /// The open Day-entry editor's date only applies on Done: on closing, a typed valid
    /// date is kept (title, time and notes are written as you type already).
    /// A title cleared in the editor is put back: Done refuses it, and closing any
    /// other way (another day or entry, quitting) saved a blank row.
    fn keep_open_entry_date(&mut self) {
        let Some(id) = self.editing else { return };
        let Some(e) = self.data.entries.iter_mut().find(|e| e.id == id) else { return };
        let mut changed = false;
        if let Some(d) = store::parse_date(&self.edit_date)
            && e.date != d
        {
            e.date = d;
            changed = true;
        }
        if e.title.trim().is_empty() && e.title != self.edit_title {
            e.title = self.edit_title.clone();
            changed = true;
        }
        if changed {
            self.mark_dirty();
        }
    }

    fn mark_dirty(&mut self) {
        self.rev = self.rev.wrapping_add(1);
        self.dirty_since.get_or_insert_with(Instant::now);
    }

    /// Saves everything that changed; false when something could not be written
    /// (a retry is then planned).
    fn save_now(&mut self) -> bool {
        let mut ok = true;
        if let Err(e) = self.data.save_if_changed(&mut self.data_saved) {
            self.status = Some((format!("Saving failed: {e}"), Instant::now()));
            eprintln!("tempus: saving failed: {e}");
            ok = false;
        }
        if !self.chat.save_if_dirty() {
            self.status = Some(("Saving the chat failed".into(), Instant::now()));
            ok = false;
        }
        if !self.sealed.save_if_dirty() {
            self.status = Some(("Saving the sealed documents failed".into(), Instant::now()));
            ok = false;
        }
        // a failed save of the plugin is retried here too, so closing waits for it
        if self.plugin.as_mut().is_some_and(|p| !p.retry_save()) {
            self.status = Some(("Saving failed".into(), Instant::now()));
            ok = false;
        }
        if !self.trades.save_if_dirty() {
            self.status = Some(("Saving the portfolio failed".into(), Instant::now()));
            ok = false;
        }
        if self.layout_dirty {
            match layout::save(&self.layout) {
                Ok(()) => self.layout_dirty = false,
                Err(e) => {
                    eprintln!("tempus: saving the layout failed: {e}");
                    self.status = Some((format!("Saving the layout failed: {e}"), Instant::now()));
                    ok = false;
                }
            }
        }
        if ok {
            self.dirty_since = None;
            self.save_failures = 0;
            // a close held back earlier is settled: a later failure must hold one back again
            self.close_warned = None;
        } else {
            // try again later (5 s, 10 s, ... up to 5 min) instead of waiting for the next edit
            let wait = 5u64 << self.save_failures.min(6);
            self.save_failures += 1;
            self.dirty_since = Some(Instant::now() + Duration::from_secs(wait.min(300)));
        }
        ok
    }

    /// Saving runs here, from `logic`, because eframe skips `ui` while the window is
    /// minimised: edits, a fired price alert or a close there would otherwise not be saved.
    fn autosave(&mut self, ctx: &egui::Context) {
        if self.chat.dirty() || self.trades.dirty() || self.sealed.dirty() || self.plugin_unsaved() {
            // not `mark_dirty`: the chat is not in the day index (and stays dirty until saved)
            self.dirty_since.get_or_insert_with(Instant::now);
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            // first of all: later starts hear "closing" (and wait for the lock), not
            // "ok" (and leave), also while the saving below takes its time
            self.raise.closing.store(true, Ordering::SeqCst);
            // a start that was told "ok" a moment ago left, counting on this window:
            // stay open for it (its raise is shown next frame). Not on `tempus quit`.
            let raced = self.raise.raise.load(Ordering::SeqCst) != RAISE_NONE
                || self.raised_at.is_some_and(|t| t.elapsed() < Duration::from_millis(500));
            if raced && !crate::quit::requested() {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                self.raise.closing.store(false, Ordering::SeqCst);
                self.raised_at = None;
                return;
            }
            // a copied password must not outlive Tempus in the clipboard
            if let Some(p) = &mut self.plugin {
                p.wipe_clipboard(ctx);
            }
            self.sealed.wipe_clipboard(ctx);
            // an entry open in the plugin is saved too (a failed save keeps the window open)
            if let Some(p) = &mut self.plugin {
                p.keep_open_draft();
            }
            self.keep_open_entry_date();
            let ok = self.save_now();
            // a failed save keeps the window open once, so the edits are not lost
            // unseen; closing again (or a stop signal) closes anyway
            let warned = self.close_warned.is_some_and(|t| t.elapsed() < Duration::from_secs(30));
            if !ok && !warned && !crate::quit::requested() {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                self.close_warned = Some(Instant::now());
                self.say("Saving failed: your last changes are not on disk. Close again to quit anyway.");
                // stays open: later starts may bring it to the front again
                self.raise.closing.store(false, Ordering::SeqCst);
            }
            return;
        }
        // (after a failed save `dirty_since` lies in the future: the retry time)
        let due = |t: Instant| t + Duration::from_millis(800);
        if let Some(t) = self.dirty_since
            && Instant::now() >= due(t)
        {
            self.save_now();
        }
        // still dirty (not due yet, or the save just failed): wake up when it is due
        if let Some(t) = self.dirty_since {
            let wait = due(t).saturating_duration_since(Instant::now());
            ctx.request_repaint_after(wait + Duration::from_millis(50));
        }
    }

    fn say(&mut self, s: impl Into<String>) {
        self.status = Some((s.into(), Instant::now()));
    }

    fn track_window(&mut self, ctx: &egui::Context) {
        if self.frames < 25 {
            return; // let the window manager settle first
        }
        let (outer, inner, fs, max) = ctx.input(|i| {
            let v = i.viewport();
            (
                v.outer_rect,
                v.inner_rect,
                v.fullscreen.unwrap_or(false),
                v.maximized,
            )
        });
        let st = &mut self.data.settings;
        let mut changed = false;
        if !fs
            && let Some(m) = max
            && st.maximized != m
        {
            st.maximized = m;
            changed = true;
        }
        // position and size only of the normal window: a maximised or fullscreen one
        // sits in the monitor's corner and would lose the normal spot
        if !fs
            && max != Some(true)
            && let Some(o) = outer
        {
            let p = [o.min.x.round(), o.min.y.round()];
            if st.dashboard_pos != Some(p) {
                st.dashboard_pos = Some(p);
                changed = true;
            }
        }
        if !fs
            && max != Some(true)
            && let Some(r) = inner
        {
            let sz = [r.width().round(), r.height().round()];
            if st.dashboard_size != Some(sz) {
                st.dashboard_size = Some(sz);
                changed = true;
            }
        }
        if changed {
            self.mark_dirty();
        }
    }

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        let fs = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(!fs));
        self.data.settings.fullscreen = !fs;
        self.mark_dirty();
    }

    fn keys(&mut self, ctx: &egui::Context) {
        let typing = ctx.memory(|m| m.focused().is_some());
        let (f11, pgup, pgdn, quit, esc, zoom) = ctx.input(|i| {
            (
                i.key_pressed(Key::F11),
                i.key_pressed(Key::PageUp),
                i.key_pressed(Key::PageDown),
                i.modifiers.ctrl && i.key_pressed(Key::Q),
                i.key_pressed(Key::Escape),
                i.zoom_delta() != 1.0,
            )
        });
        if f11 {
            self.toggle_fullscreen(ctx);
        }
        if quit {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        // month keys only on the dashboard (the photo viewer uses ←/→ itself)
        let cards = self.page == Page::Cards;
        // not while typing: PageUp then belongs to the text field
        if pgup && cards && !typing {
            self.cal.step(-1);
        }
        if pgdn && cards && !typing {
            self.cal.step(1);
        }
        // egui clears the focus in the pass an Escape comes in: see `focused_last_frame`
        if esc && (typing || self.focused_last_frame) {
            ctx.memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
            // this Esc only leaves the field: else the page drawn next (the photo viewer,
            // which checks for typing first) sees no field focused and takes it as "back",
            // dropping what was typed in its album field
            ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
        }
        if !typing && cards {
            let (l, r) = ctx.input(|i| {
                (
                    i.key_pressed(Key::ArrowLeft),
                    i.key_pressed(Key::ArrowRight),
                )
            });
            if l {
                self.cal.step(-1);
            }
            if r {
                self.cal.step(1);
            }
        }
        let z = ctx.zoom_factor();
        if zoom || (z - self.data.settings.zoom).abs() > 0.001 {
            self.data.settings.zoom = z;
            self.mark_dirty();
        }
    }

    /// Read the GPU load now and then and freeze the sky while something else needs the card.
    fn watch_gpu(&mut self, ctx: &egui::Context) {
        let s = &self.data.settings;
        if s.background != Background::MilkyWay || !s.auto_freeze {
            self.gov.release_busy();
            self.gov.want(/* on = */ false, || {});
            return;
        }
        // the readings come from a thread of their own: no repaints just to take them, and
        // none at all while the window is minimised (no sky to spare then)
        let minimised = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        let wake = ctx.clone();
        self.gov.want(!minimised, move || wake.request_repaint());
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        let now = Local::now();
        let (fs, max) = ui.ctx().input(|i| {
            let v = i.viewport();
            (v.fullscreen.unwrap_or(false), v.maximized.unwrap_or(false))
        });
        // The top bar stands in for the title bar: drag its empty space to move the
        // window, double-click to maximise. Added before the bar's own widgets, so the
        // buttons on top of it keep their clicks.
        if !fs && self.top_h > 0.0 {
            let screen = ui.ctx().content_rect();
            let strip = egui::Rect::from_min_max(screen.min, egui::pos2(screen.max.x, self.top_h));
            let grab = ui.interact(
                strip,
                ui.scope_id().with("window-drag"),
                egui::Sense::click_and_drag(),
            );
            if grab.double_clicked() {
                ui.ctx().send_viewport_cmd(ViewportCommand::Maximized(!max));
            } else if grab.drag_started_by(egui::PointerButton::Primary) {
                ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
            }
        }
        let bar = egui::Panel::top("top")
            .frame(
                egui::Frame::new().inner_margin(egui::Margin::symmetric(18, 10)),
            )
            .show_separator_line(false)
            .show(ui, |ui| {
                // text here is not for selecting: a drag on the clock moves the window too
                ui.style_mut().interaction.selectable_labels = false;
                // Row 1: clock and date on the left, window controls and view buttons
                // on the right. Row 2: the pages and the sticky notes. Two rows so
                // nothing is pushed off a narrow window.
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(now.format("%H:%M").to_string())
                            .size(44.0)
                            .strong(),
                    );
                    ui.add_space(10.0);
                    ui.vertical(|ui| {
                        ui.add_space(6.0);
                        ui.label(RichText::new(now.format("%A %-d %B %Y").to_string()).size(20.0));
                        ui.label(
                            RichText::new(format!("week {}", now.iso_week().week()))
                                .color(theme::MUTED),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        if win_button(ui, WinButton::Close)
                            .on_hover_text("Close (Ctrl+Q)")
                            .clicked()
                        {
                            ui.ctx().send_viewport_cmd(ViewportCommand::Close);
                        }
                        if !fs {
                            let kind = if max { WinButton::Restore } else { WinButton::Maximize };
                            if win_button(ui, kind)
                                .on_hover_text(if max { "Restore" } else { "Maximise" })
                                .clicked()
                            {
                                ui.ctx().send_viewport_cmd(ViewportCommand::Maximized(!max));
                            }
                            if win_button(ui, WinButton::Minimize)
                                .on_hover_text("Minimise")
                                .clicked()
                            {
                                ui.ctx().send_viewport_cmd(ViewportCommand::Minimized(true));
                            }
                        }
                        ui.spacing_mut().item_spacing.x = 12.0;
                        ui.separator();
                        if ui
                            .button(if fs { "Window" } else { "Fullscreen" })
                            .on_hover_text("F11")
                            .clicked()
                        {
                            self.toggle_fullscreen(ui.ctx());
                        }
                        if ui.button("Settings").clicked() {
                            if self.show_settings {
                                self.close_settings();
                            } else {
                                self.show_settings = true;
                            }
                        }
                        if self.data.settings.background == Background::MilkyWay {
                            let now = Instant::now();
                            let label = match self.gov.frozen() {
                                None => "Pause sky",
                                Some(Frozen::Manual) => "Resume sky",
                                Some(Frozen::Busy { .. }) => "Resume sky (GPU busy)",
                            };
                            if ui
                                .button(label)
                                .on_hover_text(self.gov.describe(now))
                                .clicked()
                            {
                                self.gov.toggle(now);
                                ui.ctx().request_repaint();
                            }
                        }
                    });
                });
                ui.add_space(8.0);
                // Row 2, left to right; wraps onto a third line if the window is narrower
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(12.0, 8.0);
                    // the sticky notes first: always in reach (unless turned off in Settings)
                    let notes_on = self.data.settings.sticky_notes;
                    if notes_on
                        && ui
                            .button(RichText::new("+ Sticky note").color(theme::FOLLOW))
                        .clicked()
                    {
                        // open it on the dashboard: without a position XWayland puts it
                        // at (0,0), which no monitor covers on some screen layouts
                        // (the rect is in zoomed points, a window position is not)
                        let z = ui.ctx().zoom_factor();
                        let at = ui.ctx().input(|i| i.viewport().inner_rect).map(|r| {
                            format!("{},{}", (r.min.x * z + 60.0).round(), (r.min.y * z + 90.0).round())
                        });
                        let mut args = vec!["note", "--new"];
                        if let Some(a) = at.as_deref() {
                            args.extend(["--at", a]);
                        }
                        match notes::spawn_self(&args) {
                            Ok(()) => self.say("New note opened"),
                            Err(e) => self.say(format!("Could not open a note: {e}")),
                        }
                    }
                    if notes_on
                        && ui
                            .button("Show notes")
                        .on_hover_text("Open every sticky note, hidden ones too")
                        .clicked()
                    {
                        let n = notes::open_all(/* all = */ true);
                        self.say(if n == 1 { "Opened 1 note".to_owned() } else { format!("Opened {n} notes") });
                    }
                    if notes_on
                        && ui
                            .button("Hide notes")
                        .on_hover_text("Hide every open sticky note (kept; “Show notes” brings them back)")
                        .clicked()
                    {
                        match notes::hide_all(/* hidden = */ true) {
                            Ok(n) => self.say(if n == 1 { "Hid 1 note".to_owned() } else { format!("Hid {n} notes") }),
                            Err(e) => self.say(format!("Could not hide the notes: {e}")),
                        }
                    }
                    // private pages: not offered at all in streamer mode
                    if !self.data.settings.streamer_mode {
                        if notes_on {
                            ui.separator();
                        }
                        if self.page != Page::Cards
                            && ui.button(RichText::new("◀ Dashboard").strong()).clicked()
                        {
                            self.page = Page::Cards;
                        }
                        // behind the Trades card's lock when it has one
                        if self.page != Page::Trades
                            && self.data.settings.trades_card
                            && self.trades_open()
                            && ui
                                .button("📈 Portfolio")
                                .on_hover_text("Your Bitcoin trades against the live price")
                                .clicked()
                        {
                            self.page = Page::Trades;
                        }
                        // these pages have a password of their own: a mild gold tint
                        let private = |ui: &mut egui::Ui, text: &str| {
                            ui.add(
                                egui::Button::new(RichText::new(text).color(theme::LOCKED_TEXT))
                                    .fill(theme::LOCKED_TINT)
                                    .stroke(egui::Stroke::new(1.0, theme::LOCKED_EDGE)),
                            )
                        };
                        let plugin_label = self.plugin.as_ref().and_then(|p| p.page_label());
                        if let Some(label) = plugin_label
                            && self.page != Page::Plugin
                            && private(ui, &label).clicked()
                        {
                            self.page = Page::Plugin;
                        }
                        if self.page != Page::Photos && private(ui, "Photo safe").clicked() {
                            self.page = Page::Photos;
                        }
                        if self.page != Page::Sealed
                            && private(ui, "🔒 Sealed documents")
                                .on_hover_text("Private writing (a will, letters), sealed with a password of its own")
                                .clicked()
                        {
                            self.page = Page::Sealed;
                        }
                    }
                    if let Some((msg, t)) = &self.status
                        && let Some(left) = Duration::from_secs(5).checked_sub(t.elapsed())
                    {
                        ui.add_space(8.0);
                        ui.label(RichText::new(msg).color(theme::MUTED));
                        // come back to take it away, also when nothing else repaints
                        ui.ctx().request_repaint_after(left + Duration::from_millis(10));
                    }
                });
            });
        self.top_h = bar.response.rect.max.y;
    }

    /// Without a frame from the window manager the window edges resize it themselves.
    fn resize_edges(&self, ctx: &egui::Context) {
        use egui::{CursorIcon as C, ResizeDirection as D};
        let (fs, max, pos, pressed) = ctx.input(|i| {
            let v = i.viewport();
            (
                v.fullscreen.unwrap_or(false),
                v.maximized.unwrap_or(false),
                i.pointer.hover_pos(),
                i.pointer.primary_pressed(),
            )
        });
        let Some(p) = pos else { return };
        if fs || max {
            return;
        }
        let r = ctx.content_rect();
        let (edge, corner) = (5.0, 16.0);
        let near = |d: f32, m: f32| (0.0..m).contains(&d);
        let (l, rt) = (p.x - r.min.x, r.max.x - p.x);
        let (t, b) = (p.y - r.min.y, r.max.y - p.y);
        let on_edge = near(l, edge) || near(rt, edge) || near(t, edge) || near(b, edge);
        if !on_edge {
            return;
        }
        let (west, east) = (near(l, corner), near(rt, corner));
        let (north, south) = (near(t, corner), near(b, corner));
        let hit = match (north, south, west, east) {
            (true, _, true, _) => (D::NorthWest, C::ResizeNorthWest),
            (true, _, _, true) => (D::NorthEast, C::ResizeNorthEast),
            (_, true, true, _) => (D::SouthWest, C::ResizeSouthWest),
            (_, true, _, true) => (D::SouthEast, C::ResizeSouthEast),
            _ if near(t, edge) => (D::North, C::ResizeNorth),
            _ if near(b, edge) => (D::South, C::ResizeSouth),
            _ if near(l, edge) => (D::West, C::ResizeWest),
            _ => (D::East, C::ResizeEast),
        };
        ctx.set_cursor_icon(hit.1);
        if pressed {
            ctx.send_viewport_cmd(ViewportCommand::BeginResize(hit.0));
        }
    }

    fn day_panel(&mut self, ui: &mut egui::Ui, today: NaiveDate) {
        let day = self.cal.selected;
        let mut changed = false;
        // another day picked while an entry's editor was open: it is closed the way
        // Done closes it (a typed valid date applies now), not left open out of sight
        // to move the entry later, at the next Edit or at quit
        if let Some(id) = self.editing
            && self.data.entries.iter().find(|e| e.id == id).is_none_or(|e| e.date != day)
        {
            self.keep_open_entry_date();
            self.editing = None;
        }
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(day.day().to_string())
                    .size(44.0)
                    .strong()
                    .color(if day == today {
                        theme::ACCENT
                    } else {
                        theme::TEXT
                    }),
            );
            ui.vertical(|ui| {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(day.format("%A").to_string())
                        .size(20.0)
                        .strong(),
                );
                ui.label(
                    RichText::new(format!(
                        "{} · week {}",
                        day.format("%B %Y"),
                        day.iso_week().week()
                    ))
                    .color(theme::MUTED),
                );
            });
            let (rel, col) = schedule::relative_day(day, today);
            ui.add_space(8.0);
            egui::Frame::new()
                .fill(theme::DAY)
                .corner_radius(10)
                .inner_margin(egui::Margin::symmetric(8, 2))
                .show(ui, |ui| ui.label(RichText::new(rel).color(col)));
            if day != today {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Back to today").clicked() {
                        self.cal.go_to(today);
                    }
                });
            }
        });
        ui.add_space(6.0);
        // add form
        let mut add = false;
        ui.horizontal(|ui| {
            // Enter in the time or notes field adds too, so the focus is not just dropped
            // (the next arrow key would page the month)
            let enter = |ui: &egui::Ui, r: &egui::Response| r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            let time = ui.add(
                egui::TextEdit::singleline(&mut self.form.time)
                    .hint_text("time")
                    .desired_width(64.0),
            );
            let w = (ui.available_width() - 250.0).max(120.0);
            let r = ui.add(
                egui::TextEdit::singleline(&mut self.form.title)
                    .hint_text(format!("Add to {}…", day.format("%a %-d %b")))
                    .desired_width(w),
            );
            let notes = ui.add(
                egui::TextEdit::singleline(&mut self.form.notes)
                    .hint_text("notes (optional)")
                    .desired_width(150.0),
            );
            if enter(ui, &r) || enter(ui, &time) || enter(ui, &notes) {
                add = true;
                // back to the title: for the next one, or because it is still empty
                r.request_focus();
            }
            if ui.button(RichText::new("Add").strong()).clicked() {
                add = true;
            }
        });
        if add && !self.form.title.trim().is_empty() {
            let id = self.data.new_id();
            self.data.entries.push(Entry {
                id,
                date: day,
                time: self.form.time.trim().to_owned(),
                title: self.form.title.trim().to_owned(),
                notes: self.form.notes.trim().to_owned(),
                done: false,
                ..Default::default()
            });
            self.form.title.clear();
            self.form.notes.clear();
            self.form.time.clear();
            changed = true;
        }
        ui.add_space(4.0);

        egui::ScrollArea::vertical()
            .id_salt("day-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let mut ids: Vec<((u8, u32, String), u64)> = self
                    .data
                    .entries
                    .iter()
                    .filter(|e| e.date == day)
                    .map(|e| (store::time_key(&e.time), e.id))
                    .collect();
                ids.sort();
                let mut delete = None;
                // one click on the bin only asks: there is no undo, and every other list
                // (notes, follow-ups, trades, photos, documents) asks first too
                let armed = self.confirm_entry_delete;
                let mut arm = armed;
                // (entry, its date) whose editor opens; applied after the loop
                let mut start_edit = None;
                for (_, id) in &ids {
                    let Some(e) = self.data.entries.iter_mut().find(|e| e.id == *id) else {
                        continue;
                    };
                    if self.editing == Some(e.id) {
                        // fixed ids: the list re-sorts by time while it is typed, and a
                        // field moving to another spot would get a new automatic id and
                        // lose the keyboard focus mid-word
                        let fid = |what: &str| egui::Id::unique(("entry-edit", what, *id));
                        egui::Frame::new()
                            .fill(theme::CARD)
                            .corner_radius(8)
                            .inner_margin(8)
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    changed |= ui
                                        .add(
                                            egui::TextEdit::singleline(&mut e.time)
                                                .id(fid("time"))
                                                .desired_width(64.0),
                                        )
                                        .changed();
                                    changed |= ui
                                        .add(
                                            egui::TextEdit::singleline(&mut e.title)
                                                .id(fid("title"))
                                                .desired_width((ui.available_width() - 260.0).max(120.0)),
                                        )
                                        .changed();
                                    ui.label("date");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.edit_date)
                                            .id(fid("date"))
                                            .desired_width(100.0),
                                    );
                                    let date = store::parse_date(&self.edit_date);
                                    // a date that is not understood keeps the editor open
                                    // (the message below says so), else the change is lost
                                    // an empty title would leave a blank row: the editor stays open too
                                    if ui.button("Done").clicked()
                                        && !e.title.trim().is_empty()
                                        && let Some(d) = date
                                    {
                                        if d != e.date {
                                            e.date = d;
                                            changed = true;
                                        }
                                        self.editing = None;
                                    }
                                });
                                if e.title.trim().is_empty() {
                                    ui.colored_label(theme::OVERDUE, "The title cannot be empty.");
                                }
                                if store::parse_date(&self.edit_date).is_none() {
                                    ui.colored_label(
                                        theme::OVERDUE,
                                        "Date not understood (use 2026-11-26 or 26/11/2026).",
                                    );
                                }
                                changed |= ui
                                    .add(
                                        egui::TextEdit::multiline(&mut e.notes)
                                            .id(fid("notes"))
                                            .hint_text("notes")
                                            .desired_rows(2)
                                            .desired_width(f32::INFINITY),
                                    )
                                    .changed();
                            });
                        continue;
                    }
                    ui.horizontal(|ui| {
                        changed |= ui.checkbox(&mut e.done, "").changed();
                        if !e.time.is_empty() {
                            ui.label(RichText::new(&e.time).color(theme::ENTRY).monospace());
                        }
                        let mut t = RichText::new(&e.title);
                        if e.done {
                            t = t.strikethrough().color(theme::FAINT);
                        }
                        // the buttons first, from the right, then the text cut short in what
                        // is left (full text on hover), so a long title or a pasted link
                        // cannot push Edit and the bin off the card
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if armed == Some(e.id) {
                                if ui.small_button("Keep").clicked() {
                                    arm = None;
                                }
                                if ui.small_button(RichText::new("Delete").color(theme::OVERDUE)).clicked() {
                                    delete = Some(e.id);
                                    arm = None;
                                }
                            } else if ui.small_button("🗑").on_hover_text("Delete").clicked() {
                                arm = Some(e.id);
                            }
                            if ui.small_button("Edit").clicked() {
                                start_edit = Some((e.id, e.date));
                            }
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                let r = ui.add(egui::Label::new(t).sense(egui::Sense::click()).truncate());
                                if !e.notes.is_empty() {
                                    ui.add(egui::Label::new(RichText::new(&e.notes).small().color(theme::MUTED)).truncate());
                                }
                                if r.on_hover_text("Double-click to edit").double_clicked() {
                                    start_edit = Some((e.id, e.date));
                                }
                            });
                        });
                    });
                }
                if let Some((id, date)) = start_edit {
                    // the open editor's date only applies on Done: keep a typed, valid
                    // date instead of dropping it when another entry is opened
                    // (and a cleared title is put back)
                    self.keep_open_entry_date();
                    self.editing = Some(id);
                    self.edit_date = date.format("%Y-%m-%d").to_string();
                    self.edit_title = self.data.entries.iter().find(|e| e.id == id).map(|e| e.title.clone()).unwrap_or_default();
                }
                // armed on an entry no longer listed here (another day): not kept for later
                self.confirm_entry_delete = arm.filter(|a| ids.iter().any(|(_, id)| id == a));
                if let Some(id) = delete {
                    self.data.entries.retain(|e| e.id != id);
                    changed = true;
                }
                // follow-ups on this day (not while the Follow-ups card is locked shut)
                let mut any = false;
                let fu_closed = self.closed(Card::FollowUps);
                for f in self.data.followups.iter_mut().filter(|_| !fu_closed) {
                    for p in f.dates.iter_mut().filter(|p| p.date == day) {
                        if !any {
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new("Follow-ups this day")
                                    .small()
                                    .color(theme::MUTED),
                            );
                            any = true;
                        }
                        ui.horizontal(|ui| {
                            changed |= ui.checkbox(&mut p.done, "").changed();
                            let mut t = RichText::new(&f.title).color(theme::FOLLOW);
                            if p.done {
                                t = t.strikethrough().color(theme::FAINT);
                            }
                            ui.label(t);
                        });
                    }
                }
                // EDS calendar events on this day
                let mut eds_any = false;
                for cal in &self.eds_cals {
                    let day_events: Vec<_> =
                        cal.events.iter().filter(|e| e.date == day).collect();
                    if day_events.is_empty() {
                        continue;
                    }
                    eds_any = true;
                    ui.add_space(6.0);
                    ui.label(RichText::new(&cal.name).small().color(cal.color));
                    for ev in day_events {
                        ui.horizontal(|ui| {
                            ui.add_space(10.0);
                            if !ev.time.is_empty() {
                                ui.label(
                                    RichText::new(&ev.time).color(cal.color).monospace(),
                                );
                            }
                            ui.label(&ev.summary);
                        });
                    }
                }
                if ids.is_empty() && !any && !eds_any {
                    ui.label(RichText::new("Nothing on this day.").color(theme::MUTED));
                }
            });
        if changed {
            self.mark_dirty();
        }
    }

    /// Start a news / weather / EDS fetch when one is due (background threads).
    fn refresh_feeds(&mut self, ctx: &egui::Context) {
        let ed = self.data.settings.news_edition.clone();
        if !ed.is_empty() && self.news.due(&ed, Duration::from_secs(15 * 60)) {
            let code = ed.clone();
            self.news
                .fetch(ctx, ed, move || feeds::fetch_news(&code, 5));
        }
        self.fetch_weather(ctx, /* force = */ false);
        if self.eds.due("eds", Duration::from_secs(60)) {
            self.eds
                .fetch(ctx, "eds".into(), eds::fetch_calendars);
        }
        // copy the calendars only when a new fetch has landed, not every frame
        let fetched = self.eds.with(|st| st.fetched);
        if fetched != self.eds_seen {
            self.eds_seen = fetched;
            self.eds_cals = self.eds.with(|st| st.data.clone()).unwrap_or_default();
        }
    }

    fn news_ui(&mut self, ui: &mut egui::Ui) {
        let mut changed = false;
        let mut reload = false;
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let s = &mut self.data.settings;
                if !s.news_edition.is_empty() {
                    let age = self.news.with(|st| {
                        st.ok_at.map(|t| {
                            format!("Updated {} min ago. Reload now", t.elapsed().as_secs() / 60)
                        })
                    });
                    // one fetch at a time: every click would start another thread + request
                    let busy = self.news.with(|st| st.busy);
                    reload = ui
                        .add_enabled(!busy, egui::Button::new("↻").small())
                        .on_hover_text(age.unwrap_or_else(|| "Reload now".into()))
                        .clicked();
                    if busy {
                        ui.spinner();
                    }
                }
                let shown = feeds::edition(&s.news_edition).map_or("Off", |e| e.name);
                egui::ComboBox::from_id_salt("news-edition")
                    .selected_text(shown)
                    .width((ui.available_width() - 8.0).clamp(80.0, 220.0))
                    .truncate()
                    .height(420.0)
                    .show_ui(ui, |ui| {
                        changed |= ui
                            .selectable_value(&mut s.news_edition, String::new(), "Off")
                            .changed();
                        for e in feeds::EDITIONS {
                            changed |= ui
                                .selectable_value(&mut s.news_edition, e.code.to_owned(), e.name)
                                .changed();
                        }
                    })
                    .response
                    .on_hover_text("Country for the headlines");
            });
        });
        if changed {
            self.mark_dirty();
        }
        if reload {
            let ed = self.data.settings.news_edition.clone();
            let code = ed.clone();
            self.news
                .fetch(ui.ctx(), ed, move || feeds::fetch_news(&code, 5));
        }
        ui.add_space(4.0);
        if self.data.settings.news_edition.is_empty() {
            ui.label(RichText::new("News is off. Pick a country above.").color(theme::MUTED));
            return;
        }
        let now = Local::now();
        let (items, err, busy) = self.news.with(|st| {
            (
                st.data.clone().unwrap_or_default(),
                st.error.clone(),
                st.busy,
            )
        });
        if let Some(e) = &err {
            ui.label(RichText::new(format!("Could not load the news: {e}")).color(theme::OVERDUE));
        }
        if items.is_empty() {
            if busy {
                ui.label(RichText::new("Loading headlines…").color(theme::MUTED));
            }
            return;
        }
        egui::ScrollArea::vertical()
            .id_salt("news-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for (i, h) in items.iter().enumerate() {
                    let resp = egui::Frame::new()
                        .inner_margin(egui::Margin::symmetric(6, 5))
                        .corner_radius(6)
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal_top(|ui| {
                                ui.label(
                                    RichText::new(format!("{}", i + 1))
                                        .size(20.0)
                                        .strong()
                                        .color(theme::ACCENT),
                                );
                                ui.vertical(|ui| {
                                    ui.add(
                                        egui::Label::new(RichText::new(&h.title).size(15.5)).wrap(),
                                    );
                                    let mut meta = h.source.clone();
                                    if let Some(t) = h.published {
                                        if !meta.is_empty() {
                                            meta.push_str(" · ");
                                        }
                                        meta.push_str(&feeds::age(t, now));
                                    }
                                    ui.label(RichText::new(meta).small().color(theme::MUTED));
                                });
                            });
                        })
                        .response
                        .interact(egui::Sense::click());
                    if resp.hovered() {
                        ui.painter().rect_stroke(
                            resp.rect,
                            6.0,
                            egui::Stroke::new(1.0, theme::CARD_HOVER),
                            egui::StrokeKind::Inside,
                        );
                    }
                    if resp
                        .on_hover_text("Open in the browser")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                        && !h.link.is_empty()
                    {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(&h.link));
                    }
                }
            });
    }

    /// Fetch the weather for the set town when due, or now (`force`, the reload button).
    fn fetch_weather(&self, ctx: &egui::Context, force: bool) {
        let city = self.data.settings.weather_city.trim().to_owned();
        let at = self.data.settings.weather_at;
        let key = weather_key(&city, at);
        if !city.is_empty() && (force || self.weather.due(&key, Duration::from_secs(30 * 60))) {
            self.weather.fetch(ctx, key, move || feeds::fetch_weather(&city, at));
        }
    }

    /// The towns matching `typed` under the town field (searched once the typing pauses);
    /// the one clicked.
    fn place_list(&mut self, ui: &mut egui::Ui, typed: bool, text: &str) -> Option<feeds::GeoPlace> {
        const PAUSE: Duration = Duration::from_millis(300);
        // the geocoder gets the name only: "Gent, Be" and "Gent, Bel" are one search
        let name = feeds::split_place(text).0;
        if typed {
            self.city_typed = Some(crate::boot::Boot::now());
        }
        if let Some(t) = self.city_typed {
            let left = PAUSE.saturating_sub(t.elapsed());
            if !left.is_zero() {
                ui.ctx().request_repaint_after(left);
            } else {
                self.city_typed = None;
                // the geocoder finds nothing for one letter
                if name.chars().count() >= 2 && self.places.due(name, Duration::MAX) {
                    let q = name.to_owned();
                    self.places.fetch(ui.ctx(), q.clone(), move || feeds::search_places(&q));
                }
            }
        }
        if name.chars().count() < 2 {
            return None;
        }
        let (err, busy) = self.places.with(|st| (st.error.clone(), st.busy));
        // only the towns for this very name, never the list of an earlier one
        let found = self.places.data_for(name);
        if busy {
            ui.spinner();
        }
        if let Some(e) = err {
            ui.label(RichText::new(e).color(theme::OVERDUE));
        }
        let found = found?;
        if found.is_empty() {
            ui.label(RichText::new("no town or city found by that name").color(theme::MUTED));
            return None;
        }
        let mut picked = None;
        egui::ScrollArea::vertical()
            .id_salt("place-scroll")
            .max_height(160.0)
            .show(ui, |ui| {
                for p in found {
                    if ui.selectable_label(false, p.label()).clicked() {
                        picked = Some(p);
                    }
                }
            });
        picked
    }

    fn weather_ui(&mut self, ui: &mut egui::Ui) {
        let (w, err, busy) = self
            .weather
            .with(|st| (st.data.clone(), st.error.clone(), st.busy));
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.city_edit.is_none()
                    && ui
                        .small_button("✏")
                        .on_hover_text("Change the town or city")
                        .clicked()
                {
                    self.city_edit = Some(self.data.settings.weather_city.clone());
                }
                // a failed fetch is not retried for up to half an hour: this asks now
                if !self.data.settings.weather_city.trim().is_empty()
                    && ui
                        .add_enabled(!busy, egui::Button::new("↻").small())
                        .on_hover_text("Get the weather again")
                        .clicked()
                {
                    self.fetch_weather(&ui.ctx().clone(), /* force = */ true);
                }
                if busy {
                    ui.spinner();
                }
            });
        });
        if self.data.settings.weather_city.trim().is_empty() && self.city_edit.is_none() {
            self.city_edit = Some(String::new());
        }
        if let Some(buf) = &mut self.city_edit {
            let mut set = false;
            let mut cancel = false;
            let mut typed = false;
            ui.horizontal(|ui| {
                let r = ui.add(
                    egui::TextEdit::singleline(buf)
                        .hint_text("town or city")
                        .desired_width((ui.available_width() - 110.0).max(80.0)),
                );
                typed = r.changed();
                set = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                set |= ui.button("Set").clicked();
                if !self.data.settings.weather_city.trim().is_empty() {
                    cancel = ui.small_button("✖").clicked();
                }
            });
            let typed_text = buf.trim().to_owned();
            let done = if let Some(p) = self.place_list(ui, typed, &typed_text) {
                self.data.settings.weather_city = p.label();
                self.data.settings.weather_at = Some((p.latitude, p.longitude));
                true
            } else if set && !typed_text.is_empty() {
                // typed and Set without a pick: the name is looked up as before; the same
                // label Set again keeps its picked spot (a lookup may find another town)
                if typed_text != self.data.settings.weather_city {
                    self.data.settings.weather_at = None;
                }
                self.data.settings.weather_city = typed_text;
                true
            } else {
                false
            };
            if done {
                self.mark_dirty();
            }
            if done || cancel {
                self.city_edit = None;
                self.city_typed = None;
                self.places = Feed::default(); // a fetch still running lands in the dropped one
            }
        }
        if let Some(e) = &err {
            ui.label(RichText::new(e).color(theme::OVERDUE));
        }
        let Some(w) = w else {
            if busy {
                ui.label(RichText::new("Loading…").color(theme::MUTED));
            }
            return;
        };
        ui.label(RichText::new(&w.place).color(theme::MUTED));
        let (sky, words) = feeds::describe(w.code);
        ui.horizontal(|ui| {
            crate::icons::weather(ui, sky, w.is_day, 48.0);
            ui.label(
                RichText::new(deg(w.temp))
                    .size(40.0)
                    .strong(),
            );
            ui.vertical(|ui| {
                ui.label(RichText::new(words).strong());
                ui.label(
                    RichText::new(format!("feels {} · wind {}", deg(w.feels), wind(w.wind)))
                        .small()
                        .color(theme::MUTED),
                );
            });
        });
        ui.add_space(4.0);
        egui::Grid::new("forecast")
            .num_columns(4)
            .spacing([10.0, 4.0])
            .show(ui, |ui| {
                // by date, not by row: an old forecast (offline, after midnight) must not
                // call yesterday "Today"
                // the days are the city's own dates: its "today" can differ from the PC's
                let today = w.city_today(self.today);
                for d in w.days.iter().filter(|d| d.date >= today) {
                    let days = (d.date - today).num_days();
                    let name = match days {
                        0 => "Today".to_owned(),
                        1 => "Tomorrow".to_owned(),
                        _ => d.date.format("%A").to_string(),
                    };
                    ui.label(RichText::new(name).color(if days == 0 {
                        theme::TEXT
                    } else {
                        theme::MUTED
                    }));
                    let (sky, words) = feeds::describe(d.code);
                    crate::icons::weather(ui, sky, /* is_day = */ true, 22.0).on_hover_text(words);
                    ui.label(format!("{} / {}", deg(d.max), deg(d.min)));
                    let rc = if d.rain.is_some_and(|r| r >= 50) {
                        theme::ACCENT
                    } else {
                        theme::MUTED
                    };
                    let rain = d.rain.map_or("rain –".to_owned(), |r| format!("rain {r}%"));
                    ui.label(RichText::new(rain).small().color(rc));
                    ui.end_row();
                }
            });
    }

    fn is_locked(&self, card: Card) -> bool {
        crate::cardlock::find(&self.data.settings.locks, card).is_some()
    }

    fn lock_cards(&mut self) {
        if !self.unlocked.is_empty() || !self.unlock_pw.is_empty() {
            crate::store::forget_typed_text();
        }
        self.unlocked.clear();
        self.unlock_pw.clear(); // zeroized on drop
        // a "Wrong password" belongs to that try: not shown again on the next lock
        self.unlock_msg = None;
    }

    /// Locked cards close again after the lock time without any use of the dashboard.
    fn tick_card_locks(&mut self, ctx: &egui::Context) {
        let minutes = self.data.settings.vault_lock_minutes.max(1);
        let limit = Duration::from_secs(u64::from(minutes) * 60);
        // a password typed into a locked card but never sent: wiped after the lock time
        let typed = self.unlock_pw.values().any(|p| !p.is_empty());
        match crate::boot::typed_left(&mut self.unlock_typed, typed, limit) {
            Some(left) if left.is_zero() => {
                crate::store::forget_typed_text();
                self.unlock_pw.clear(); // zeroized on drop
            }
            Some(left) => ctx.request_repaint_after(left),
            None => {}
        }
        if self.unlocked.is_empty() {
            self.cards_active = crate::boot::Boot::now();
            return;
        }
        // the time first: the input that wakes the window must not count as use
        if self.cards_active.elapsed() >= limit {
            self.lock_cards();
            ctx.request_repaint();
            return;
        }
        if crate::store::used_now(ctx, "cards") {
            self.cards_active = crate::boot::Boot::now();
        }
        ctx.request_repaint_after(limit.saturating_sub(self.cards_active.elapsed()));
    }

    fn locked_card_ui(&mut self, ui: &mut egui::Ui, card: Card) {
        ui.add_space(6.0);
        ui.label(RichText::new("🔒 This card is locked").color(theme::LOCKED_TEXT));
        if self.data.settings.streamer_mode {
            // streamer mode relocks every frame: a field here would eat what is typed
            ui.label(RichText::new("Switch streamer mode off in Settings to unlock it").color(theme::MUTED));
            return;
        }
        let w = ui.available_width().min(240.0);
        let pw = self.unlock_pw.entry(card).or_insert_with(crate::store::secret_field);
        let r = ui.add(
            egui::TextEdit::singleline(&mut **pw)
                .password(true)
                .hint_text("password")
                .desired_width(w)
                .id_salt(("card-unlock", card)),
        );
        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        // Enter on an empty field drops its focus: take it back, else the next key goes
        // nowhere (and the arrows page the month)
        if enter && pw.is_empty() {
            r.request_focus();
        }
        if (ui.button("Unlock").clicked() || enter) && !pw.is_empty() {
            let ok = crate::cardlock::find(&self.data.settings.locks, card).is_some_and(|l| l.check(pw));
            self.unlock_pw.remove(&card);
            crate::store::forget_typed_text();
            if ok {
                self.unlocked.insert(card);
                self.cards_active = crate::boot::Boot::now();
                self.unlock_msg = None;
            } else {
                self.unlock_msg = Some((card, "Wrong password".into()));
                r.request_focus();
            }
        }
        if let Some((c, m)) = &self.unlock_msg
            && *c == card
        {
            ui.label(RichText::new(m).color(theme::OVERDUE));
        }
    }

    /// Settings → Card locks. True when the settings changed (save them).
    fn card_locks_ui(&mut self, ui: &mut egui::Ui) -> bool {
        use crate::secure::MIN_PASSWORD;
        use zeroize::Zeroize;
        let mut changed = false;
        ui.vertical(|ui| {
            ui.label(
                RichText::new(
                    "A password on a card hides it until it is typed; it locks again with the \
                     lock time of Settings. Locked cards have a gold title strip.",
                )
                .small()
                .color(theme::MUTED),
            );
            egui::Grid::new("card-locks").num_columns(2).spacing([10.0, 4.0]).show(ui, |ui| {
                for card in layout::ALL.into_iter().chain([Card::Trades]) {
                    let locked = self.is_locked(card);
                    ui.label(if locked {
                        RichText::new(format!("🔒 {}", card.title())).color(theme::LOCKED_TEXT)
                    } else {
                        RichText::new(card.title())
                    });
                    let editing = self.lock_edit.as_ref().is_some_and(|e| e.card == card);
                    if !editing {
                        let label = if locked { "Remove lock…" } else { "Set password…" };
                        if ui.small_button(label).clicked() {
                            // the replaced editor is zeroized on drop; its undo history too
                            if self.lock_edit.is_some() {
                                crate::store::forget_typed_text();
                            }
                            self.lock_edit = Some(LockEdit {
                                card,
                                remove: locked,
                                pw: crate::store::secret_field(),
                                pw2: crate::store::secret_field(),
                            });
                            self.lock_msg = None;
                        }
                    } else {
                        ui.label(RichText::new("(below)").small().color(theme::MUTED));
                    }
                    ui.end_row();
                }
                // not on stream: the plugin's card, page and messages are hidden then, so its
                // name is too
                if let Some(p) = self.plugin.as_ref().filter(|_| !self.data.settings.streamer_mode) {
                    ui.label(RichText::new(format!("🔑 {}", p.name())).color(theme::LOCKED_TEXT));
                    ui.label(RichText::new("own password").small().color(theme::MUTED));
                    ui.end_row();
                }
            });
            if let Some(e) = &mut self.lock_edit {
                ui.add_space(4.0);
                let card = e.card;
                let mut done = false;
                let mut result: Option<(String, bool)> = None;
                let mut cancelled = false;
                if e.remove {
                    ui.label(format!("Remove the lock on {}: type its password", card.title()));
                    ui.add(egui::TextEdit::singleline(&mut *e.pw).password(true).hint_text("current password").desired_width(220.0));
                    ui.horizontal(|ui| {
                        if ui.button("Remove the lock").clicked() {
                            let ok = crate::cardlock::find(&self.data.settings.locks, card).is_some_and(|l| l.check(&e.pw));
                            if ok {
                                self.data.settings.locks.retain(|l| l.card != card);
                                self.unlocked.remove(&card);
                                self.unlock_msg = None;
                                changed = true;
                                done = true;
                                result = Some((format!("{} is no longer locked", card.title()), false));
                            } else {
                                result = Some(("Wrong password".into(), true));
                            }
                            e.pw.zeroize();
                        }
                        if ui.button("Cancel").clicked() {
                            done = true;
                            cancelled = true;
                        }
                    });
                } else {
                    ui.label(format!("Password for {}", card.title()));
                    ui.add(
                        egui::TextEdit::singleline(&mut *e.pw)
                            .password(true)
                            .hint_text(format!("new password (at least {MIN_PASSWORD})"))
                            .desired_width(220.0),
                    );
                    // as for the sealed documents and the photo safe
                    if !e.pw.is_empty() {
                        let (score, word) = crate::secure::strength(&e.pw);
                        ui.label(RichText::new(format!("strength: {word}")).small().color(if score >= 3 { theme::ENTRY } else { theme::FOLLOW }));
                    }
                    ui.add(egui::TextEdit::singleline(&mut *e.pw2).password(true).hint_text("the same again").desired_width(220.0));
                    ui.horizontal(|ui| {
                        if ui.button("Lock the card").clicked() {
                            if e.pw.chars().count() < MIN_PASSWORD {
                                result = Some((format!("Use at least {MIN_PASSWORD} characters"), true));
                            } else if *e.pw != *e.pw2 {
                                result = Some(("The two passwords differ".into(), true));
                            } else {
                                match crate::cardlock::CardLock::new(card, &e.pw, crate::secure::DEFAULT_KDF) {
                                    Ok(l) => {
                                        self.data.settings.locks.retain(|l| l.card != card);
                                        self.data.settings.locks.push(l);
                                        self.unlocked.remove(&card);
                                        self.unlock_msg = None;
                                        changed = true;
                                        done = true;
                                        result = Some((format!("{} is locked", card.title()), false));
                                    }
                                    Err(err) => result = Some((format!("Could not set it: {err}"), true)),
                                }
                            }
                            e.pw.zeroize();
                            e.pw2.zeroize();
                        }
                        if ui.button("Cancel").clicked() {
                            done = true;
                            cancelled = true;
                        }
                    });
                }
                if done {
                    self.lock_edit = None; // zeroized on drop
                }
                // egui's undo history of the fields keeps the typed text too, also after a
                // wrong or refused password (Ctrl+Z in the field brought it back)
                if done || result.is_some() {
                    crate::store::forget_typed_text();
                }
                if result.is_some() {
                    self.lock_msg = result;
                } else if cancelled {
                    // a "Wrong password" from before is no longer about anything on screen
                    self.lock_msg = None;
                }
            }
            if let Some((m, err)) = &self.lock_msg {
                ui.label(RichText::new(m).color(if *err { theme::OVERDUE } else { theme::MUTED }));
            }
        });
        changed
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        let mut changed = false;
        let mut reopen_notes = false;
        // scrolls, so the lower rows (card locks, data folder, plugin settings) stay in
        // reach on a small window or at a big zoom
        let max_h = (ctx.content_rect().height() - 40.0).max(200.0);
        egui::Window::new("Settings").open(&mut open).resizable(false).collapsible(false).vscroll(true).max_height(max_h).show(ctx, |ui| {
            let s = &mut self.data.settings;
            egui::Grid::new("settings").num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
                ui.label("opencode command");
                changed |= ui.text_edit_singleline(&mut s.opencode_cmd).changed();
                ui.end_row();
                ui.label("opencode model");
                changed |= ui
                    .add(egui::TextEdit::singleline(&mut s.opencode_model).hint_text("default (provider/model)"))
                    .changed();
                ui.end_row();
                ui.label("Claude Code command");
                changed |= ui.text_edit_singleline(&mut s.claude_cmd).changed();
                ui.end_row();
                ui.label("Claude model");
                changed |= ui.add(egui::TextEdit::singleline(&mut s.claude_model).hint_text("default")).changed();
                ui.end_row();
                ui.label("Zoom");
                let mut z = self.zoom_edit.unwrap_or_else(|| ctx.zoom_factor());
                let r = ui.add(egui::Slider::new(&mut z, 0.6..=2.0).step_by(0.05).custom_parser(typed_number));
                // only a change made on the slider: on its first frame it clamps and
                // rounds a zoom set with Ctrl +/- (0.2-5.0, any value) and calls that a
                // change, which would move the zoom just by opening Settings
                let touched = r.dragged() || r.drag_stopped() || r.has_focus() || r.clicked();
                if r.changed() && touched {
                    self.zoom_edit = Some(z);
                }
                // apply once the slider is let go (or changed by keys / typing)
                if !r.dragged()
                    && let Some(z) = self.zoom_edit.take()
                    && (z - ctx.zoom_factor()).abs() > 0.001
                {
                    ctx.set_zoom_factor(z);
                }
                ui.end_row();
                ui.label("Start fullscreen");
                changed |= ui.checkbox(&mut s.fullscreen, "").changed();
                ui.end_row();
                ui.label("Background");
                let before = s.background;
                egui::ComboBox::from_id_salt("background")
                    .selected_text(s.background.label())
                    .show_ui(ui, |ui| {
                        for b in Background::ALL {
                            ui.selectable_value(&mut s.background, b, b.label());
                        }
                    });
                changed |= s.background != before;
                if !self.sky.available() {
                    ui.label(RichText::new("(not on this graphics driver)").color(theme::MUTED));
                }
                ui.end_row();
                ui.label("Sky and GPU load");
                changed |= ui
                    .checkbox(&mut s.auto_freeze, "Freeze while the GPU is busy")
                    .on_hover_text(
                        "At 60 % GPU load or more the moving sky stops for at least 5 minutes, \
                         then until the load is back to 40 % or less",
                    )
                    .changed();
                ui.end_row();
                ui.label("Streamer mode");
                changed |= ui
                    .checkbox(&mut s.streamer_mode, "Hide the private card")
                    .on_hover_text(
                        "Takes the private card off the dashboard and locks it, hides the \
                         private pages and keeps locked cards locked. \
                         It all comes back when you switch this off here.",
                    )
                    .changed();
                ui.end_row();
                ui.label("Locks");
                ui.horizontal(|ui| {
                    ui.label("lock after");
                    changed |= ui
                        .add(egui::DragValue::new(&mut s.vault_lock_minutes).range(1..=240))
                        .changed();
                    ui.label("min without use");
                });
                ui.end_row();
                ui.label("Trades card");
                ui.horizontal(|ui| {
                    changed |= ui
                        .checkbox(&mut s.trades_card, "Show")
                        .on_hover_text("The BTC price and your portfolio (amounts hidden in streamer mode). Switched off, price alerts are not checked either")
                        .changed();
                    ui.label("sell fee");
                    changed |= ui
                        .add(
                            // the same range the file accepts (store.rs), else opening Settings
                            // clamps a saved value and saves it
                            egui::DragValue::new(&mut s.sell_fee_pct)
                                .range(0.0..=10.0)
                                .speed(0.01)
                                .fixed_decimals(2)
                                .suffix(" %")
                                .custom_parser(typed_number),
                        )
                        .on_hover_text("Your exchange's taker fee for your volume tier: what a market sell costs")
                        .changed();
                });
                ui.end_row();
                ui.label("Price from");
                ui.horizontal(|ui| self.trades.source_ui(ui));
                ui.end_row();
                ui.label("Price alert sound");
                ui.horizontal(|ui| {
                    changed |= ui
                        .checkbox(&mut s.alert_sound, "Quiet chime")
                        .on_hover_text("Two soft notes on the speakers when a price alert fires")
                        .changed();
                    let mut pct = (s.alert_volume * 100.0).round();
                    let r = ui.add_enabled(
                        s.alert_sound,
                        egui::Slider::new(&mut pct, 5.0..=60.0).suffix(" %").step_by(5.0).fixed_decimals(0),
                    );
                    if r.changed() {
                        s.alert_volume = pct / 100.0;
                        changed = true;
                    }
                    if ui
                        .add_enabled(s.alert_sound, egui::Button::new("Test"))
                        .on_hover_text("Play the chime once")
                        .clicked()
                    {
                        crate::trades::play_chime(/* up = */ true, &s.chime());
                    }
                });
                ui.end_row();
                ui.label("Sticky notes");
                if ui
                    .checkbox(&mut s.sticky_notes, "On")
                    .on_hover_text("Off: no note buttons, and the notes stay closed (for when another app shows them)")
                    .changed()
                {
                    // off closes the open notes without marking them hidden: on brings them back
                    if s.sticky_notes {
                        reopen_notes = true;
                    } else {
                        if let Err(e) = notes::hide_all(/* hidden = */ false) {
                            eprintln!("tempus: cannot close the open notes: {e}");
                        }
                    }
                    changed = true;
                }
                ui.end_row();
                ui.label("Sticky notes opacity");
                let mut o = store::clamp_note_opacity(s.note_opacity);
                let r = ui
                    .add(
                        egui::Slider::new(&mut o, store::NOTE_OPACITY_MIN..=1.0)
                            .step_by(0.05)
                            .custom_formatter(|v, _| format!("{:.0} %", v * 100.0))
                            .custom_parser(|t| typed_number(t).map(|v| v / 100.0)),
                    )
                    .on_hover_text("How solid the note paper is. The text stays solid. Open notes follow within a few seconds.");
                if r.changed() {
                    s.note_opacity = o;
                    changed = true;
                }
                ui.end_row();
                ui.label("Encryption");
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("All Tempus data files are encrypted; the key is in your GNOME keyring.")
                            .small()
                            .color(theme::MUTED),
                    );
                    if s.streamer_mode {
                        ui.label(RichText::new("(recovery code hidden in streamer mode)").small().color(theme::MUTED));
                        self.show_recovery = false;
                    } else if self.show_recovery {
                        if let Some(code) = crate::crypt::recovery_code() {
                            // to be written down, not copied: Ctrl+C on a selectable label puts
                            // the whole data key on the clipboard (and in clipboard history),
                            // with nothing to wipe it again
                            ui.add(egui::Label::new(RichText::new(code.as_str()).monospace().strong()).selectable(false));
                            ui.label(
                                RichText::new(
                                    "Write this down and keep it somewhere safe (not on this PC). \
                                     It opens your Tempus data if the keyring is ever lost. \
                                     Anyone who has it and your files can read them.",
                                )
                                .small()
                                .color(theme::MUTED),
                            );
                        }
                        if ui.button("Hide recovery code").clicked() {
                            self.show_recovery = false;
                        }
                    } else if ui.button("Show recovery code").clicked() {
                        self.show_recovery = true;
                    }
                });
                ui.end_row();
                ui.label("Card layout");
                if ui.button("Reset to the default").clicked() {
                    self.layout = layout::default_layout_for(s.trades_card);
                    self.layout_dirty = true;
                    changed = true;
                }
                ui.end_row();
                ui.label("Data folder");
                let dir = store::data_dir();
                if ui.link(dir.display().to_string()).on_hover_text("Open in the file manager").clicked() {
                    // reaped on a thread (no zombie per click); an absolute path (TEMPUS_DATA_DIR=-x would be read as an option), and no
                    // stdin/stdout shared with Tempus
                    let shown = std::path::absolute(&dir).unwrap_or_else(|_| dir.clone());
                    let mut cmd = std::process::Command::new("xdg-open");
                    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null());
                    if let Err(e) = store::spawn_reaped(store::foreign(&mut cmd).arg(&shown)) {
                        self.status = Some((format!("Could not open the folder: {e}"), Instant::now()));
                    }
                }
                ui.end_row();
            });
            ui.add_space(6.0);
            egui::CollapsingHeader::new(RichText::new("🔒 Card locks").color(theme::LOCKED_TEXT))
                .id_salt("card-locks-header")
                .show(ui, |ui| changed |= self.card_locks_ui(ui));
            ui.add_space(6.0);
            let on_stream = self.data.settings.streamer_mode;
            if let Some(p) = &mut self.plugin
                && !on_stream
                && let Some(heading) = p.settings_heading()
            {
                egui::CollapsingHeader::new(heading)
                    .id_salt("plugin-header")
                    .default_open(true)
                    .show(ui, |ui| p.settings_ui(ui));
                ui.add_space(6.0);
            }
            ui.label(
                RichText::new("Keys: F11 fullscreen · PgUp/PgDn or Left/Right month (year in the year view) · Ctrl +/- zoom · Ctrl+Q quit")
                    .small()
                    .color(theme::MUTED),
            );
        });
        if open {
            self.show_settings = true;
        } else {
            self.close_settings();
        }
        if changed {
            self.mark_dirty();
        }
        // a note reads the setting from planner.json as it starts: saved first
        if reopen_notes && self.save_now() {
            notes::open_all(/* all = */ false);
        }
    }

    /// Closing Settings (its X or the top-bar button): the recovery code and a half
    /// typed card-lock password are not shown again on the next open.
    fn close_settings(&mut self) {
        self.show_settings = false;
        self.show_recovery = false;
        // a half-typed card-lock password: its undo history goes too, as on Cancel
        if self.lock_edit.take().is_some() {
            crate::store::forget_typed_text();
        }
        self.lock_msg = None;
    }
}

impl CardUi for Dashboard {
    fn card_ui(&mut self, ui: &mut egui::Ui, card: Card) {
        if self.is_locked(card) {
            if !self.unlocked.contains(&card) {
                self.locked_card_ui(ui, card);
                return;
            }
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .small_button(RichText::new("🔒 Lock").color(theme::LOCKED_TEXT))
                        .on_hover_text("Lock this card again now")
                        .clicked()
                    {
                        self.unlocked.remove(&card);
                        // as the lock by time: text typed in the card goes from egui's memory
                        crate::store::forget_typed_text();
                    }
                });
            });
            // locked just now: draw it locked from this frame on, not its content once more
            if !self.unlocked.contains(&card) {
                self.locked_card_ui(ui, card);
                return;
            }
        }
        let today = self.today;
        match card {
            Card::Almanac => {
                let index = std::mem::take(&mut self.index);
                // the GNOME events belong to the Day card: while it is locked their
                // calendar names ("Lawyer", ...) stay off the legend too
                let day_closed = self.closed(Card::Day);
                let eds_legends: Vec<(&str, egui::Color32)> = self
                    .eds_cals
                    .iter()
                    .filter(|c| !day_closed && !c.events.is_empty())
                    .map(|c| (c.name.as_str(), c.color))
                    .collect();
                self.cal.almanac(ui, &index, today, &eds_legends);
                self.index = index;
            }
            Card::Timer => self.timer.ui(ui),
            Card::Weather => self.weather_ui(ui),
            Card::Day => {
                if self.cal.view == CalView::Year {
                    let index = std::mem::take(&mut self.index);
                    self.cal.year_page(ui, &index, today);
                    self.index = index;
                } else {
                    self.day_panel(ui, today);
                }
            }
            Card::FollowUps => {
                if self.sched.ui(ui, &mut self.data, &mut self.cal, today) {
                    self.mark_dirty();
                }
            }
            Card::News => self.news_ui(ui),
            Card::Chat => {
                if self.chat.ui(ui, &mut self.data.settings) {
                    self.mark_dirty();
                }
            }
            Card::Trades => {
                let private = !self.data.settings.streamer_mode;
                let fee = self.data.settings.sell_fee_pct;
                if self.trades.card_ui(ui, private, fee) && private {
                    self.page = Page::Trades;
                }
            }
            // (hidden in streamer mode; checked again to be sure)
            Card::Plugin => {
                if !self.data.settings.streamer_mode
                    && let Some(p) = &mut self.plugin
                {
                    p.card_ui(ui);
                }
            }
        }
    }

    fn card_locked(&self, card: Card) -> bool {
        card == Card::Plugin || self.is_locked(card)
    }

    fn card_title(&mut self, card: Card) -> String {
        if self.is_locked(card) {
            let t = card.title();
            return if self.unlocked.contains(&card) { format!("🔓 {t}") } else { format!("🔒 {t} (locked)") };
        }
        match card {
            Card::Day if self.cal.view == CalView::Year => format!("Year {}", self.cal.year),
            Card::Day if self.cal.selected == self.today => "Today".into(),
            Card::Day => self.cal.selected.format("%a %-d %b").to_string(),
            Card::News => feeds::edition(&self.data.settings.news_edition)
                .map_or("News".into(), |e| format!("News · {}", e.name)),
            Card::Plugin => self.plugin.as_ref().map_or_else(|| card.title().to_owned(), |p| p.card_title()),
            Card::Trades => format!("Trades · {}", self.trades.market()),
            Card::Weather => {
                let city = self.data.settings.weather_city.trim();
                if city.is_empty() { "Weather".into() } else { format!("Weather · {city}") }
            }
            c => c.title().to_owned(),
        }
    }
}

impl eframe::App for Dashboard {
    // Runs even while the window is minimised (`ui` does not).
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // the plugin's start hook before any other (`logic` runs before `ui`)
        if !self.plugin_started {
            self.plugin_started = true;
            if let Some(p) = &mut self.plugin {
                p.on_start();
            }
        }
        // `tempus quit` or a stop signal: close the normal way, which saves first
        if crate::quit::requested() {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        // Tempus was started again (menu, dock): bring this window to the front.
        let ask = self.raise.raise.swap(RAISE_NONE, Ordering::SeqCst);
        if ask != RAISE_NONE {
            self.raised_at = Some(Instant::now());
            ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
            // `tempus --fullscreen` / `--windowed`: this time only, as at a start (the
            // setting stays as it is)
            match ask {
                RAISE_FULLSCREEN => ctx.send_viewport_cmd(ViewportCommand::Fullscreen(true)),
                RAISE_WINDOWED => ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false)),
                _ => {}
            }
            ctx.send_viewport_cmd(ViewportCommand::Focus);
        }
        let timer_open = !self.closed(Card::Timer);
        self.timer.tick(ctx, timer_open);
        if self.timer.take_changed() && !crate::timer::save(&self.timer) {
            self.timer.save_failed();
        }
        self.watch_gpu(ctx);
        if self.data.settings.streamer_mode {
            if let Some(p) = &mut self.plugin {
                p.lock(ctx);
            }
            self.photos.lock();
            self.sealed.lock(ctx);
            self.lock_cards();
        }
        // also while the window is minimised
        let streamer = self.data.settings.streamer_mode;
        let lock_minutes = self.data.settings.vault_lock_minutes;
        if let Some(p) = &mut self.plugin {
            p.tick(ctx, lock_minutes);
            if let Some(m) = p.message(streamer) {
                self.say(m);
            }
        }
        self.photos.tick(ctx, self.data.settings.vault_lock_minutes);
        self.sealed.tick(ctx, self.data.settings.vault_lock_minutes);
        self.tick_card_locks(ctx);
        // price alerts keep working while the window is minimised or on another page
        let chime = self.data.settings.chime();
        let trades_open = self.trades_open();
        self.trades.tick(ctx, self.data.settings.trades_card, trades_open, &chime);
        // a chat reply keeps coming in while the Chat card is not drawn (minimised,
        // another page, card locked), so it is saved with the rest
        if self.chat.drain() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        self.autosave(ctx);
        crate::store::apply_forget_typed_text(ctx);
    }

    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        // also when closed without a close request (a stop signal)
        self.raise.closing.store(true, Ordering::SeqCst);
        // a reply that finished after the last frame; one still running is cut off
        self.chat.drain();
        self.chat.finish_interrupted();
        // an entry still open in the plugin (closed without a close request: a stop signal)
        if let Some(p) = &mut self.plugin {
            p.keep_open_draft();
        }
        // a date typed in an open Day-entry editor
        self.keep_open_entry_date();
        // edits made in the very last frame
        if self.dirty_since.is_some()
            || self.chat.dirty()
            || self.trades.dirty()
            || self.layout_dirty
            || self.sealed.dirty()
            || self.plugin_unsaved()
        {
            self.save_now();
        }
        // a running timer (its label may have been edited since the last save)
        if !crate::timer::save(&self.timer) {
            eprintln!("tempus: saving the timer failed");
        }
        if let Some(gl) = gl {
            self.sky.destroy(gl);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.frames += 1;
        // GNOME places a new window itself and ignores the start position, so move the
        // window to its saved spot once it is mapped, and only then go fullscreen
        // (fullscreen uses the monitor the window is on).
        if self.frames == 2
            && let Some(p) = self.data.settings.dashboard_pos
        {
            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(egui::pos2(p[0], p[1])));
        }
        if self.frames == 8 {
            if self.start_fullscreen {
                ctx.send_viewport_cmd(ViewportCommand::Fullscreen(true));
            } else if self.start_maximized {
                ctx.send_viewport_cmd(ViewportCommand::Maximized(true));
            }
        }
        if self.frames < 25 {
            ctx.request_repaint_after(Duration::from_millis(40));
        }
        self.track_window(&ctx);
        self.keys(&ctx);
        let now_day = Local::now().date_naive();
        if now_day != self.today {
            // past midnight: a Day card that was on "today" follows to the new day,
            // so new entries do not land on yesterday
            if self.cal.selected == self.today {
                self.cal.go_to(now_day);
            }
            self.today = now_day;
        }
        self.rebuild_index();

        // backdrop first: the panels on top of it have no fill of their own
        let screen = ctx.content_rect();
        let bg = self.data.settings.background;
        if bg == Background::Plain
            || !self.sky.paint(
                &ctx,
                screen,
                bg == Background::MilkyWay,
                self.gov.frozen().is_some(),
            )
        {
            ctx.layer_painter(egui::LayerId::background())
                .rect_filled(screen, 0.0, theme::BG);
        }

        self.top_bar(ui);
        self.refresh_feeds(&ctx);

        // the cards, each on its own spot
        let mut lay = std::mem::take(&mut self.layout);
        // no plugin, or streamer mode: the plugin card is not drawn at all, not even its title
        if lay.set_plugin(self.plugin.is_some() && !self.data.settings.streamer_mode) {
            self.layout_dirty = true;
            self.mark_dirty();
        }
        if lay.set_trades(self.data.settings.trades_card) {
            self.layout_dirty = true;
            self.mark_dirty();
        }
        if self.data.settings.streamer_mode
            || (self.page == Page::Trades && (!self.trades_open() || !self.data.settings.trades_card))
        {
            self.page = Page::Cards;
        }
        self.trades.refresh(
            &ctx,
            self.page == Page::Cards && self.data.settings.trades_card && self.trades_open(),
            self.page == Page::Trades,
        );
        let margin = egui::Margin { left: 10, right: 10, top: 0, bottom: 10 };
        let edited = match self.page {
            Page::Cards => egui::CentralPanel::default()
                .frame(egui::Frame::new().inner_margin(margin))
                .show(ui, |ui| lay.ui(ui, &mut *self))
                .inner,
            Page::Plugin | Page::Photos | Page::Sealed | Page::Trades => {
                let page = self.page;
                egui::CentralPanel::default()
                    .frame(egui::Frame::new().inner_margin(margin))
                    .show(ui, |ui| {
                        egui::Frame::new()
                            .fill(theme::GLASS)
                            .stroke(egui::Stroke::new(1.0, theme::GLASS_EDGE))
                            .corner_radius(14)
                            .inner_margin(16)
                            .show(ui, |ui| {
                                ui.set_min_size(ui.available_size());
                                match page {
                                    Page::Photos => self.photos.page_ui(ui),
                                    Page::Sealed => self.sealed.page_ui(ui),
                                    Page::Trades => {
                                        let fee = self.data.settings.sell_fee_pct;
                                        self.trades.page_ui(ui, fee)
                                    }
                                    _ => {
                                        if let Some(p) = &mut self.plugin {
                                            p.page_ui(ui);
                                        }
                                    }
                                }
                            });
                    });
                false
            }
        };
        self.layout = lay;
        if edited {
            self.layout_dirty = true;
            self.mark_dirty();
        }

        if self.show_settings {
            self.settings_window(&ctx);
        }
        if let Some(p) = &mut self.plugin {
            p.windows(&ctx);
        }
        // last, so its cursor wins over the widgets under the edge
        self.resize_edges(&ctx);

        // the day index is a frame behind an edit made above: draw once more
        if self.index_key != Some(self.index_key()) {
            ctx.request_repaint();
        }

        // (saving: `autosave`, called from `logic`)
        if let Some(t) = self.dirty_since {
            // an edit in this frame: wake `logic` when its save is due
            let wait = (t + Duration::from_millis(850)).saturating_duration_since(Instant::now());
            ctx.request_repaint_after(wait);
        }
        // clock: repaint at the next minute boundary (cheap when idle)
        let secs = 60 - Local::now().second() as u64;
        ctx.request_repaint_after(Duration::from_secs(secs.clamp(1, 60)));
        self.focused_last_frame = ctx.memory(|m| m.focused().is_some());
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn two_towns_under_one_label_are_two_weather_keys() {
        let a = super::weather_key("Springfield", Some((43.3, -72.5)));
        assert_ne!(a, super::weather_key("Springfield", Some((39.8, -89.6))));
        assert_ne!(a, super::weather_key("Springfield", None));
    }

    use super::typed_number;

    #[test]
    fn settings_numbers_take_a_decimal_comma() {
        assert_eq!(typed_number("0,25"), Some(0.25));
        assert_eq!(typed_number(" 0.25 % "), Some(0.25));
        assert_eq!(typed_number("−1,5"), Some(-1.5));
        assert_eq!(typed_number("50"), Some(50.0));
        assert_eq!(typed_number("abc"), None);
        assert_eq!(typed_number("inf"), None);
    }
}
