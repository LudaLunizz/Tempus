// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Countdown timer card. When it runs out: a desktop notification, the window asks for
//! attention, and the card flashes for a while.

#![forbid(unsafe_code)]

use crate::theme;
use eframe::egui::{self, RichText, ViewportCommand};
use crate::boot::Boot;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

const PRESETS: [u64; 6] = [1, 5, 10, 15, 25, 60];
const FLASH: Duration = Duration::from_secs(12);
/// A renamed running timer is saved this long after the last keystroke.
const LABEL_SAVE: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Debug)]
enum State {
    Idle,
    Running { end: Boot, total: Duration },
    Paused { left: Duration, total: Duration },
    Done { at: Instant },
}

pub struct Timer {
    state: State,
    minutes: String,
    pub label: String,
    /// started, paused, stopped...: to be saved (see [`Timer::take_changed`])
    changed: bool,
    /// The label of an active timer was edited at this time: saved once typing stops.
    label_dirty: Option<Instant>,
    /// The last save failed (a full disk): tried again at this time, `take_changed` says so.
    retry_save_at: Option<Instant>,
}

/// A running or paused timer as saved in timer.json, so closing Tempus (logout,
/// `tempus quit`) does not drop it. Running = its end in wall-clock time.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Saved {
    #[serde(default)]
    pub end_unix_ms: Option<i64>,
    #[serde(default)]
    pub paused_left_ms: Option<u64>,
    #[serde(default)]
    pub total_ms: u64,
    #[serde(default)]
    pub label: String,
}

impl Default for Timer {
    fn default() -> Self {
        Self {
            state: State::Idle,
            minutes: "10".into(),
            label: String::new(),
            changed: false,
            label_dirty: None,
            retry_save_at: None,
        }
    }
}

fn file() -> std::path::PathBuf {
    crate::store::data_dir().join("timer.json")
}

/// timer.json was there but could not be read (no access, a read error): it is left as
/// it is for this session instead of being replaced by an idle timer on close.
static UNREADABLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The timer as it was when Tempus closed (none, or an unreadable file: idle).
pub fn load() -> Timer {
    let mut t = Timer::default();
    match crate::store::try_load_json::<Option<Saved>>(&file()) {
        Ok(Some(s)) => t.restore(&s),
        Ok(None) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            eprintln!("tempus: the saved timer cannot be read ({e}); it is left as it is");
            UNREADABLE.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    t
}

/// Save (or clear) the running / paused timer. False when it could not be written: the
/// caller then calls [`Timer::save_failed`] so it is tried again.
pub fn save(t: &Timer) -> bool {
    if UNREADABLE.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    crate::store::save_json(&file(), &t.saved()).is_ok()
}

/// "4:05", "1:02:03"
pub fn fmt(d: Duration) -> String {
    // round up, so a running timer shows 0:01 until it really ends
    let s = d.as_millis().div_ceil(1000) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// How long until a running timer's display (whole seconds, rounded up) changes, plus a
/// millisecond so the repaint lands just after it.
fn until_next_second(left: Duration) -> Duration {
    let into = Duration::from_nanos((left.as_nanos() % 1_000_000_000) as u64);
    let next = if into.is_zero() { Duration::from_secs(1) } else { into };
    next.min(left) + Duration::from_millis(1)
}

/// Minutes as typed: "10", "2.5", "1:30" (min:sec), "1:02:03" (h:mm:ss, as `fmt` shows
/// a timer of an hour or more).
pub fn parse_minutes(s: &str) -> Option<Duration> {
    let s = s.trim().replace(',', ".");
    let secs = if s.contains(':') {
        let parts: Vec<&str> = s.split(':').map(str::trim).collect();
        if parts.len() > 3 {
            return None;
        }
        // "1:75" is no m:ss, "1:60:00" no h:mm:ss; a huge leading count must not
        // overflow (a panic in debug)
        let mut total = parts[0].parse::<u64>().ok()?;
        for part in &parts[1..] {
            let n = part.parse::<u64>().ok().filter(|n| *n < 60)?;
            total = total.checked_mul(60)?.checked_add(n)?;
        }
        total
    } else {
        (s.parse::<f64>().ok()? * 60.0).round() as u64
    };
    (secs > 0 && secs <= 24 * 3600).then(|| Duration::from_secs(secs))
}

impl Timer {
    /// What to save: None when there is nothing running or paused.
    pub fn saved(&self) -> Option<Saved> {
        let label = self.label.clone();
        match self.state {
            State::Running { end, total } => {
                let left = end.saturating_duration_since(Boot::now());
                Some(Saved {
                    end_unix_ms: Some(chrono::Utc::now().timestamp_millis() + left.as_millis() as i64),
                    paused_left_ms: None,
                    total_ms: total.as_millis() as u64,
                    label,
                })
            }
            State::Paused { left, total } => Some(Saved {
                end_unix_ms: None,
                paused_left_ms: Some(left.as_millis() as u64),
                total_ms: total.as_millis() as u64,
                label,
            }),
            State::Idle | State::Done { .. } => None,
        }
    }

    /// Put a saved timer back. One that ran out while Tempus was closed ends at
    /// once (the alarm comes on the first tick).
    pub fn restore(&mut self, s: &Saved) {
        // a damaged file must not give an end beyond the clock (the add panics, at every
        // start) or a total of 0 (the bar divides by it)
        const MAX_MS: u64 = 7 * 24 * 3600 * 1000;
        let total_ms = s.total_ms.min(MAX_MS);
        self.label = s.label.clone();
        let left_ms = if let Some(left) = s.paused_left_ms {
            left.min(MAX_MS)
        } else if let Some(end) = s.end_unix_ms {
            (end.saturating_sub(chrono::Utc::now().timestamp_millis())).clamp(0, MAX_MS as i64) as u64
        } else {
            return;
        };
        let left = Duration::from_millis(left_ms);
        let total = Duration::from_millis(total_ms.max(left_ms).max(1000));
        self.state = if s.paused_left_ms.is_some() {
            State::Paused { left, total }
        } else {
            State::Running { end: Boot::now() + left, total }
        };
    }

    /// The save after `take_changed` failed: ask again in 5 s.
    pub fn save_failed(&mut self) {
        self.retry_save_at = Some(Instant::now() + Duration::from_secs(5));
    }

    /// True once after the state changed, or a moment after the label of an active timer
    /// was edited (not on every keystroke: each save is encrypted and synced to disk).
    pub fn take_changed(&mut self) -> bool {
        if self.label_dirty.is_some_and(|at| at.elapsed() >= LABEL_SAVE) {
            self.changed = true;
        }
        if self.retry_save_at.is_some_and(|at| Instant::now() >= at) {
            self.retry_save_at = None;
            self.changed = true;
        }
        if self.changed {
            // the save writes the label too
            self.label_dirty = None;
        }
        std::mem::take(&mut self.changed)
    }

    fn start(&mut self, total: Duration) {
        self.state = State::Running {
            end: Boot::now() + total,
            total,
        };
    }

    /// Call every frame, also while the window is minimised. Returns true once when the
    /// timer runs out.
    /// `show_label`: the Timer card is open (a locked card's label stays out of the alarm).
    pub fn tick(&mut self, ctx: &egui::Context, show_label: bool) -> bool {
        match self.state {
            State::Running { end, .. } => {
                let now = Boot::now();
                if now >= end {
                    self.state = State::Done { at: Instant::now() };
                    self.changed = true;
                    self.alarm(ctx, show_label);
                    return true;
                }
                ctx.request_repaint_after(until_next_second(end.saturating_duration_since(now)));
            }
            State::Done { at } if at.elapsed() < FLASH => {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
            _ => {}
        }
        false
    }

    fn alarm(&self, ctx: &egui::Context, show_label: bool) {
        let body = if !show_label || self.label.trim().is_empty() {
            "Time is up.".to_owned()
        } else {
            format!("{}: time is up.", self.label.trim())
        };
        let mut cmd = std::process::Command::new("notify-send");
        cmd.env_remove("TEMPUS_KEY_HEX");
        cmd.args([
                "-a",
                "Tempus",
                "-i",
                "tempus",
                "-u",
                "critical",
                // a label that starts with '-' must not be read as an option
                "--",
                "Timer done",
                &body,
            ]);
        if let Err(e) = crate::store::spawn_reaped(&mut cmd) {
            eprintln!("tempus: cannot show the timer notification (notify-send: {e})");
        }
        ctx.send_viewport_cmd(ViewportCommand::RequestUserAttention(
            egui::UserAttentionType::Critical,
        ));
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let before = (self.state, self.label.clone());
        self.ui_inner(ui);
        if self.after_edit(before.0, &before.1) {
            // a paused timer does not repaint by itself: come back to save the label
            ui.ctx().request_repaint_after(LABEL_SAVE + Duration::from_millis(10));
        }
    }

    /// Mark what changed in this frame: a new state at once, a new label of an active
    /// timer once typing stops. True when a label save is waiting.
    fn after_edit(&mut self, state: State, label: &str) -> bool {
        let active = matches!(self.state, State::Running { .. } | State::Paused { .. });
        if self.state != state {
            self.changed = true;
            // saved now, with the label
            self.label_dirty = None;
        } else if active && self.label != label {
            self.label_dirty = Some(Instant::now());
        }
        self.label_dirty.is_some()
    }

    fn ui_inner(&mut self, ui: &mut egui::Ui) {
        let now = Boot::now();
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.label)
                    .hint_text("label (optional)")
                    .desired_width(ui.available_width()),
            );
        });
        ui.add_space(2.0);

        let (shown, frac, col) = match self.state {
            State::Idle => (
                parse_minutes(&self.minutes).map_or("–:––".into(), fmt),
                0.0,
                theme::MUTED,
            ),
            State::Running { end, total } => {
                let left = end.saturating_duration_since(now);
                (
                    fmt(left),
                    1.0 - left.as_secs_f32() / total.as_secs_f32(),
                    theme::TEXT,
                )
            }
            State::Paused { left, total } => (
                fmt(left),
                1.0 - left.as_secs_f32() / total.as_secs_f32(),
                theme::FOLLOW,
            ),
            State::Done { at } => {
                let on = at.elapsed() < FLASH && at.elapsed().as_millis() / 400 % 2 == 0;
                (
                    "0:00".into(),
                    1.0,
                    if on { theme::OVERDUE } else { theme::TEXT },
                )
            }
        };
        ui.vertical_centered(|ui| {
            ui.label(RichText::new(shown).size(46.0).monospace().color(col));
        });
        let bar_col = if matches!(self.state, State::Done { .. }) {
            theme::OVERDUE
        } else {
            theme::ACCENT
        };
        ui.add(
            egui::ProgressBar::new(frac.clamp(0.0, 1.0))
                .desired_height(5.0)
                .fill(bar_col),
        );
        ui.add_space(4.0);

        match self.state {
            State::Idle | State::Done { .. } => {
                ui.horizontal_wrapped(|ui| {
                    for m in PRESETS {
                        if ui.button(format!("{m} min")).clicked() {
                            self.minutes = m.to_string();
                            self.start(Duration::from_secs(m * 60));
                        }
                    }
                });
                ui.horizontal(|ui| {
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.minutes)
                            .hint_text("min")
                            .desired_width(70.0),
                    );
                    ui.label(RichText::new("min (or m:ss)").color(theme::MUTED));
                    let ok = parse_minutes(&self.minutes);
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    // Enter on minutes that do not read: keep the focus (else the arrows page
                    // the calendar)
                    if enter && ok.is_none() {
                        r.request_focus();
                    }
                    if ui
                        .add_enabled(
                            ok.is_some(),
                            egui::Button::new(RichText::new("Start").strong()),
                        )
                        .clicked()
                        || (enter && ok.is_some())
                    {
                        self.start(ok.expect("checked"));
                    }
                    if matches!(self.state, State::Done { .. }) && ui.button("OK").clicked() {
                        self.state = State::Idle;
                    }
                });
            }
            State::Running { end, total } => {
                ui.horizontal(|ui| {
                    // ran out between `tick` and this frame: stay Running, so the next
                    // tick rings instead of a silent pause at 0:00
                    if ui.button("Pause").clicked() && end > now {
                        self.state = State::Paused {
                            left: end.saturating_duration_since(now),
                            total,
                        };
                    }
                    if ui.button("+1 min").clicked() {
                        self.state = State::Running {
                            end: end + Duration::from_secs(60),
                            total: total + Duration::from_secs(60),
                        };
                    }
                    if ui.button("Stop").clicked() {
                        self.state = State::Idle;
                    }
                });
            }
            State::Paused { left, total } => {
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Resume").strong()).clicked() {
                        self.state = State::Running {
                            end: now + left,
                            total,
                        };
                    }
                    if ui.button("Stop").clicked() {
                        self.state = State::Idle;
                    }
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_timer_comes_back() {
        let mut t = Timer { label: "tea".into(), ..Default::default() };
        t.start(Duration::from_secs(600));
        let s = t.saved().unwrap();
        let mut u = Timer::default();
        u.restore(&s);
        assert_eq!(u.label, "tea");
        match u.state {
            State::Running { end, total } => {
                assert_eq!(total, Duration::from_secs(600));
                let left = end.saturating_duration_since(Boot::now()).as_secs();
                assert!((598..=600).contains(&left), "{left}");
            }
            other => panic!("{other:?}"),
        }
        // ran out while closed: ends at once
        let mut v = Timer::default();
        v.restore(&Saved { end_unix_ms: Some(1), total_ms: 1000, ..Default::default() });
        assert!(matches!(v.state, State::Running { end, .. } if end <= Boot::now()));
        // a damaged file: no panic, a sane total
        let mut w = Timer::default();
        w.restore(&Saved { end_unix_ms: Some(i64::MAX), total_ms: 0, ..Default::default() });
        match w.state {
            State::Running { total, .. } => assert_eq!(total, Duration::from_secs(7 * 24 * 3600)),
            other => panic!("{other:?}"),
        }
        let mut z = Timer::default();
        z.restore(&Saved { paused_left_ms: Some(5000), total_ms: 0, ..Default::default() });
        assert!(matches!(z.state, State::Paused { total, .. } if total == Duration::from_secs(5)));
    }

    #[test]
    fn running_timer_repaints_when_the_second_changes() {
        let ms = Duration::from_millis;
        assert_eq!(until_next_second(ms(4_250)), ms(251));
        assert_eq!(until_next_second(ms(4_000)), ms(1_001));
        assert_eq!(until_next_second(ms(300)), ms(301));
        assert_eq!(until_next_second(Duration::ZERO), ms(1));
        // the display really changes there: 0:05 now, 0:04 after the wait
        let left = ms(4_250);
        assert_eq!(fmt(left), "0:05");
        assert_eq!(fmt(left - until_next_second(left)), "0:04");
    }

    #[test]
    fn a_failed_save_is_asked_for_again() {
        let mut t = Timer::default();
        t.start(Duration::from_secs(600));
        let _ = t.take_changed();
        t.save_failed();
        assert!(!t.take_changed(), "not at once: 5 s");
        t.retry_save_at = Some(Instant::now()); // the 5 s are over
        assert!(t.take_changed());
        assert!(!t.take_changed());
    }

    #[test]
    fn a_renamed_timer_is_saved_once_typing_stops() {
        let mut t = Timer::default();
        t.start(Duration::from_secs(600));
        assert!(!t.take_changed());
        let state = t.state;
        // typing: not saved on each keystroke
        t.label = "t".into();
        assert!(t.after_edit(state, ""));
        t.label = "te".into();
        assert!(t.after_edit(state, "t"));
        assert!(!t.take_changed());
        // a moment after the last keystroke it is
        // (the monotonic clock starts at boot: within the first second there is no instant
        // that far back, so wait instead)
        let before = Instant::now();
        let long_ago = before.checked_sub(LABEL_SAVE).unwrap_or_else(|| {
            std::thread::sleep(LABEL_SAVE);
            before
        });
        t.label_dirty = Some(long_ago);
        assert!(t.take_changed());
        assert!(t.label_dirty.is_none());
        assert!(!t.take_changed());
        // a new state is saved at once, with the label waiting to be saved
        t.label = "tea".into();
        t.after_edit(state, "te");
        t.state = State::Paused { left: Duration::from_secs(5), total: Duration::from_secs(600) };
        assert!(!t.after_edit(state, "tea"));
        assert!(t.take_changed());
        assert!(t.label_dirty.is_none());
        // the label of an idle timer is not saved at all
        let mut idle = Timer { label: "x".into(), ..Timer::default() };
        assert!(!idle.after_edit(State::Idle, ""));
        assert!(!idle.take_changed());
    }

    #[test]
    fn formats() {
        assert_eq!(fmt(Duration::from_secs(245)), "4:05");
        assert_eq!(fmt(Duration::from_millis(400)), "0:01");
        assert_eq!(fmt(Duration::from_secs(3723)), "1:02:03");
    }

    #[test]
    fn parses() {
        assert_eq!(parse_minutes("10"), Some(Duration::from_secs(600)));
        assert_eq!(parse_minutes("2,5"), Some(Duration::from_secs(150)));
        assert_eq!(parse_minutes("1:30"), Some(Duration::from_secs(90)));
        assert_eq!(parse_minutes("0"), None);
        assert_eq!(parse_minutes("abc"), None);
        assert_eq!(parse_minutes("1:75"), None);
        assert_eq!(parse_minutes("307445734561825861:0"), None);
        // h:mm:ss as fmt shows it reads back
        assert_eq!(parse_minutes("1:02:03"), Some(Duration::from_secs(3723)));
        assert_eq!(parse_minutes(&fmt(Duration::from_secs(5400))), Some(Duration::from_secs(5400)));
        assert_eq!(parse_minutes("1:60:00"), None);
        assert_eq!(parse_minutes("1:2:3:4"), None);
        assert_eq!(parse_minutes("25:00:00"), None);
    }
}
