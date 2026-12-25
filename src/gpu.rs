// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Keeps the moving sky out of the way of heavy work: reads how busy the graphics card is
//! (amdgpu: `gpu_busy_percent` in sysfs) and freezes the sky while something else needs the GPU.
//!
//! The rules (all in `Governor`, which knows nothing about files or clocks, so it can be tested):
//! * running: when the load averaged over `BUSY_WINDOW` is at least `BUSY_AT`, freeze;
//! * frozen: stay frozen for at least `HOLD`, and after that until the load averaged over
//!   `IDLE_WINDOW` is at most `IDLE_AT` (a frozen sky is composed once and then only copied
//!   when the window repaints, so the load measured then is nearly all everybody else's).
//!
//! The readings are taken on a thread of their own (`Watch`): a frozen sky needs no
//! repaints just to look at the load, and none are taken while the window is minimised.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Shortest time a frozen sky stays frozen.
pub const HOLD: Duration = Duration::from_secs(300);
/// Load (percent, averaged over `BUSY_WINDOW`) from which the sky is frozen.
const BUSY_AT: f32 = 60.0;
const BUSY_WINDOW: Duration = Duration::from_secs(5);
/// Load (percent, averaged over `IDLE_WINDOW`) at or below which the card counts as idle again.
/// An idle desktop on amdgpu can sit at 20-40 %, so this is not near zero.
const IDLE_AT: f32 = 40.0;
const IDLE_WINDOW: Duration = Duration::from_secs(10);
/// Time between two readings while the load matters.
pub const POLL: Duration = Duration::from_secs(1);
/// Readings without a value in a row before the watch slows down to its long park.
const NO_READING_RUN: u8 = 5;

/// Highest load of every card that reports one, in percent; `None` when no card does
/// (nouveau, Intel, a virtual machine).
pub fn read_busy() -> Option<u32> {
    let mut best = None;
    // lint-allow(swallowed-error): no DRM devices means no GPU load to show
    for entry in std::fs::read_dir("/sys/class/drm").ok()?.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // `card1`, not `card1-DP-1` and not the render nodes (same device again)
        if !name.starts_with("card") || name.contains('-') {
            continue;
        }
        // a card that is runtime-suspended (an idle second GPU) is not read: reading its
        // load wakes it, and it then never slept while the dashboard was open
        if std::fs::read_to_string(entry.path().join("device/power/runtime_status")).is_ok_and(|s| s.trim() == "suspended") {
            continue;
        }
        let path = entry.path().join("device/gpu_busy_percent");
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(v) = text.trim().parse::<u32>()
        {
            best = best.max(Some(v));
        }
    }
    best
}

/// Why the sky stands still.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Frozen {
    /// The user pressed pause: stays until pressed again.
    Manual,
    /// The card is busy; `since` is when the freeze began.
    Busy { since: Instant },
}

#[derive(Debug, Default)]
pub struct Governor {
    state: Option<Frozen>,
    /// (when, load) readings, newest last; only as many as the longer window needs.
    samples: VecDeque<(Instant, u32)>,
    /// No automatic freeze before this time (after the user resumed by hand).
    quiet_until: Option<Instant>,
    /// Latest reading, for the tooltip.
    last: Option<u32>,
    /// When the last reading was taken.
    last_at: Option<Instant>,
    /// Readings in a row that found no card reporting its load. From `NO_READING_RUN`
    /// on there is no point asking every second (the watch thread falls back to its long
    /// park); one failed read (a card waking from runtime suspend) does not count.
    none_run: u8,
}

impl Governor {
    pub fn frozen(&self) -> Option<Frozen> {
        self.state
    }

    /// The pause button. Manual pause <-> running; pressing it while the freeze is automatic
    /// resumes at once and keeps the automatic freeze off for another `HOLD`.
    pub fn toggle(&mut self, now: Instant) {
        match self.state {
            None => {
                self.state = Some(Frozen::Manual);
                // no readings while paused: an old "(GPU 87 %)" must not stay on the hover
                self.last = None;
            }
            Some(Frozen::Manual) => self.state = None,
            Some(Frozen::Busy { .. }) => {
                self.state = None;
                self.quiet_until = Some(now + HOLD);
            }
        }
        self.samples.clear();
    }

    /// Whether a reading is wanted at all now (no point while paused by hand).
    pub fn wants_sample(&self, now: Instant) -> bool {
        match self.state {
            Some(Frozen::Manual) => false,
            Some(Frozen::Busy { since }) => now >= since + HOLD,
            None => self.quiet_until.is_none_or(|q| now >= q),
        }
    }

    /// When the next reading is due, if any is wanted: `HOLD` is not looked at while it runs.
    pub fn next_check(&self, now: Instant) -> Option<Duration> {
        if self.none_run >= NO_READING_RUN {
            return None;
        }
        match self.state {
            Some(Frozen::Manual) => None,
            Some(Frozen::Busy { since }) => Some((since + HOLD).saturating_duration_since(now).max(POLL)),
            None => Some(match self.quiet_until {
                Some(q) if now < q => q - now,
                _ => POLL,
            }),
        }
    }

    /// Time to take a reading now.
    pub fn due(&self, now: Instant) -> bool {
        self.wants_sample(now) && self.last_at.is_none_or(|t| now.duration_since(t) >= POLL)
    }

    /// The automatic freeze is switched off (or there is no moving sky): let go of it.
    pub fn release_busy(&mut self) {
        if matches!(self.state, Some(Frozen::Busy { .. })) {
            self.state = None;
        }
        self.samples.clear();
        // readings stop with the auto-freeze: the last load shown would be stale for good
        self.last = None;
    }

    /// Feed one reading (`None` = this machine cannot tell: never freezes by itself).
    pub fn sample(&mut self, now: Instant, busy: Option<u32>) {
        self.last_at = Some(now);
        self.none_run = if busy.is_some() { 0 } else { self.none_run.saturating_add(1) };
        let Some(busy) = busy else {
            self.last = None; // the tooltip must not keep showing an old figure
            if matches!(self.state, Some(Frozen::Busy { .. })) {
                self.state = None; // cannot tell when it ends: do not stay frozen forever
            }
            return;
        };
        self.last = Some(busy);
        self.samples.push_back((now, busy));
        let keep = BUSY_WINDOW.max(IDLE_WINDOW);
        while self.samples.front().is_some_and(|(t, _)| now.duration_since(*t) > keep) {
            self.samples.pop_front();
        }
        match self.state {
            Some(Frozen::Manual) => {}
            None => {
                if self.quiet_until.is_some_and(|q| now < q) {
                    return;
                }
                if let Some(avg) = self.average(now, BUSY_WINDOW)
                    && avg >= BUSY_AT
                {
                    self.state = Some(Frozen::Busy { since: now });
                    self.samples.clear(); // judge the idle phase on readings taken while frozen
                }
            }
            Some(Frozen::Busy { since }) => {
                if now < since + HOLD {
                    return;
                }
                if let Some(avg) = self.average(now, IDLE_WINDOW)
                    && avg <= IDLE_AT
                {
                    self.state = None;
                    self.samples.clear();
                }
            }
        }
    }

    /// Average of the readings of the last `window`, once they cover most of it.
    fn average(&self, now: Instant, window: Duration) -> Option<f32> {
        let recent: Vec<u32> = self
            .samples
            .iter()
            .filter(|(t, _)| now.duration_since(*t) <= window)
            .map(|(_, v)| *v)
            .collect();
        let oldest = self.samples.iter().find(|(t, _)| now.duration_since(*t) <= window)?.0;
        // need readings from (nearly) the whole window, not just the latest spike
        if now.duration_since(oldest) + POLL + POLL < window || recent.is_empty() {
            return None;
        }
        Some(recent.iter().sum::<u32>() as f32 / recent.len() as f32)
    }

    /// Text for the button's tooltip.
    pub fn describe(&self, now: Instant) -> String {
        let load = self.last.map(|l| format!(" (GPU {l} %)")).unwrap_or_default();
        match self.state {
            None => format!("Stop the moving sky and keep the picture{load}"),
            Some(Frozen::Manual) => "Paused: press to let the sky move again".to_owned(),
            Some(Frozen::Busy { since }) => {
                let left = (since + HOLD).saturating_duration_since(now).as_secs();
                if left > 0 {
                    format!(
                        "Frozen because the GPU is busy: at least {}:{:02} more, then until it is idle. Press to move again now",
                        left / 60,
                        left % 60
                    )
                } else {
                    format!("Frozen until the GPU is idle{load}. Press to move again now")
                }
            }
        }
    }
}

/// The `Governor`, fed from a thread that reads the load when `Governor::next_check` says
/// so, while readings are wanted; the window is woken only when the sky has to stop or
/// move again.
#[derive(Default)]
pub struct Watch {
    gov: Arc<Mutex<Governor>>,
    /// Readings wanted (moving sky, automatic freeze on, window not minimised).
    wanted: Arc<AtomicBool>,
    /// The reading thread, once started: woken when its next reading may come sooner.
    thread: Option<std::thread::Thread>,
    /// The thread could not be started: said once, not tried (and printed) every frame.
    spawn_failed: bool,
}

/// How long the reading thread sleeps while no reading is wanted (it is woken anyway).
const PARKED: Duration = Duration::from_secs(60);

impl Watch {
    fn lock(&self) -> MutexGuard<'_, Governor> {
        self.gov.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn frozen(&self) -> Option<Frozen> {
        self.lock().frozen()
    }

    pub fn toggle(&self, now: Instant) {
        self.lock().toggle(now);
        self.nudge();
    }

    pub fn describe(&self, now: Instant) -> String {
        self.lock().describe(now)
    }

    pub fn release_busy(&self) {
        self.lock().release_busy();
    }

    /// The governor's plan changed (pause pressed, readings wanted again): let the thread
    /// look at it now instead of at the end of its sleep.
    fn nudge(&self) {
        if let Some(t) = &self.thread {
            t.unpark();
        }
    }

    /// Say whether readings are wanted now; the first call that wants them starts the
    /// thread, which calls `wake` when the freeze begins or ends.
    pub fn want(&mut self, on: bool, wake: impl Fn() + Send + 'static) {
        if self.wanted.swap(on, Ordering::SeqCst) != on {
            self.nudge();
        }
        if self.thread.is_some() || self.spawn_failed || !on {
            return;
        }
        let (gov, wanted) = (self.gov.clone(), self.wanted.clone());
        let spawned = std::thread::Builder::new().name("gpu-watch".into()).spawn(move || {
            let lock = || gov.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                let next = if wanted.load(Ordering::SeqCst) {
                    lock().next_check(Instant::now())
                } else {
                    None
                };
                std::thread::park_timeout(next.unwrap_or(PARKED));
                let now = Instant::now();
                if !wanted.load(Ordering::SeqCst) || !lock().due(now) {
                    continue;
                }
                let busy = read_busy();
                let changed = {
                    let mut g = lock();
                    let before = g.frozen();
                    g.sample(now, busy);
                    g.frozen() != before
                };
                if changed {
                    wake(); // draw the frame that stands still (or start moving again)
                }
            }
        });
        match spawned {
            Ok(h) => self.thread = Some(h.thread().clone()),
            Err(e) => {
                self.spawn_failed = true;
                eprintln!("tempus: no GPU load watch ({e})");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed `busy` once a second for `secs` seconds from `t0`; returns the time after.
    fn feed(g: &mut Governor, t0: Instant, secs: u64, busy: u32) -> Instant {
        let mut t = t0;
        for _ in 0..secs {
            t += Duration::from_secs(1);
            g.sample(t, Some(busy));
        }
        t
    }

    #[test]
    fn no_reading_stops_the_per_second_checks() {
        let t0 = Instant::now();
        let mut g = Governor::default();
        assert_eq!(g.next_check(t0), Some(POLL));
        g.sample(t0, None);
        assert_eq!(g.next_check(t0), Some(POLL), "one failed read is not \"no card\"");
        for _ in 1..NO_READING_RUN {
            g.sample(t0, None);
        }
        assert_eq!(g.next_check(t0), None, "no card reports its load: no point asking every second");
        g.sample(t0 + POLL, Some(10));
        assert_eq!(g.next_check(t0 + POLL), Some(POLL), "a reading again: back to the normal pace");
    }

    #[test]
    fn idle_desktop_does_not_freeze() {
        let mut g = Governor::default();
        let t = feed(&mut g, Instant::now(), 60, 30);
        feed(&mut g, t, 60, 55);
        assert_eq!(g.frozen(), None);
    }

    #[test]
    fn a_short_spike_does_not_freeze() {
        let mut g = Governor::default();
        let t = feed(&mut g, Instant::now(), 20, 25);
        let t = feed(&mut g, t, 2, 100);
        feed(&mut g, t, 10, 25);
        assert_eq!(g.frozen(), None);
    }

    #[test]
    fn heavy_load_freezes_for_five_minutes_then_until_idle() {
        let mut g = Governor::default();
        let t0 = Instant::now();
        let t = feed(&mut g, t0, 10, 95);
        let Some(Frozen::Busy { since }) = g.frozen() else { panic!("not frozen") };
        // idle at once does not help: five minutes minimum
        let t = feed(&mut g, t, 200, 5);
        assert!(g.frozen().is_some());
        assert!(!g.wants_sample(t));
        // past the hold but still busy: stays frozen
        let t = feed(&mut g, t, 100, 90);
        assert!(t >= since + HOLD);
        let t = feed(&mut g, t, 30, 90);
        assert!(g.frozen().is_some());
        // idle again: resumes once the idle window is full
        let t = feed(&mut g, t, 5, 20);
        assert!(g.frozen().is_some(), "window not full yet");
        feed(&mut g, t, 10, 20);
        assert_eq!(g.frozen(), None);
    }

    #[test]
    fn manual_pause_ignores_the_gpu() {
        let mut g = Governor::default();
        let t0 = Instant::now();
        g.toggle(t0);
        assert_eq!(g.frozen(), Some(Frozen::Manual));
        assert!(!g.wants_sample(t0));
        feed(&mut g, t0, 30, 99);
        assert_eq!(g.frozen(), Some(Frozen::Manual));
        g.toggle(t0);
        assert_eq!(g.frozen(), None);
    }

    #[test]
    fn pressing_resume_during_a_busy_freeze_keeps_it_off_for_a_while() {
        let mut g = Governor::default();
        let t = feed(&mut g, Instant::now(), 10, 95);
        assert!(g.frozen().is_some());
        g.toggle(t);
        assert_eq!(g.frozen(), None);
        let t = feed(&mut g, t, 60, 95);
        assert_eq!(g.frozen(), None, "quiet period");
        assert!(!g.wants_sample(t));
        let t = t + HOLD;
        assert!(g.wants_sample(t));
        feed(&mut g, t, 10, 95);
        assert!(g.frozen().is_some());
    }

    #[test]
    fn watch_starts_no_thread_until_readings_are_wanted() {
        let mut w = Watch::default();
        w.want(false, || {});
        assert!(w.thread.is_none(), "still mode / auto-freeze off / minimised: no thread");
        w.toggle(Instant::now());
        assert_eq!(w.frozen(), Some(Frozen::Manual));
        w.toggle(Instant::now());
        assert_eq!(w.frozen(), None);
    }

    #[test]
    fn no_gpu_reading_never_freezes_and_never_sticks() {
        let mut g = Governor::default();
        let t = Instant::now();
        g.sample(t, None);
        assert_eq!(g.frozen(), None);
        let t = feed(&mut g, t, 10, 95);
        assert!(g.frozen().is_some());
        g.sample(t + Duration::from_secs(1), None);
        assert_eq!(g.frozen(), None);
    }
}
