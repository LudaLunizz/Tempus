// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! The boot clock, for timers that must count suspended time too (auto-locks,
//! the countdown timer).

use std::time::{Duration, Instant};

/// A point on the boot clock (CLOCK_BOOTTIME). Unlike `Instant` it keeps counting while
/// the PC is suspended, so a timer that ran out during sleep rings on wake-up.
#[derive(Clone, Copy, PartialEq, PartialOrd, Debug)]
pub struct Boot(Duration);

impl Boot {
    pub fn now() -> Self {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: clock_gettime only writes the timespec we pass.
        let ok = unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) } == 0;
        if !ok {
            return Boot(Duration::ZERO);
        }
        Boot(Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32))
    }

    pub fn saturating_duration_since(self, earlier: Boot) -> Duration {
        self.0.saturating_sub(earlier.0)
    }

    /// Time since this point, sleep included.
    pub fn elapsed(self) -> Duration {
        Boot::now().saturating_duration_since(self)
    }
}

/// A password typed into a locked card's field but never sent: it must not wait there
/// for the next passer-by. `since` = when the field got its first character. Returns
/// None while the field is empty, else the time left; zero = wipe the field now (and
/// `since` is reset).
pub fn typed_left(since: &mut Option<Boot>, typed: bool, limit: Duration) -> Option<Duration> {
    if !typed {
        *since = None;
        return None;
    }
    let left = limit.saturating_sub(since.get_or_insert_with(Boot::now).elapsed());
    if left.is_zero() {
        *since = None;
    }
    Some(left)
}

impl std::ops::Add<Duration> for Boot {
    type Output = Boot;
    fn add(self, d: Duration) -> Boot {
        Boot(self.0 + d)
    }
}

/// Calls `wake` soon after the PC comes back from suspend. A repaint asked with
/// `request_repaint_after` waits on `Instant` (CLOCK_MONOTONIC), which stands still
/// during sleep, while the auto-locks and the clock count sleep too: without this a lock
/// that ran out during sleep, or the clock, would wait the rest of that wait after waking.
/// A thread checks the two clocks every few seconds; it never repaints otherwise.
pub fn on_resume(wake: impl Fn() + Send + 'static) {
    const EVERY: Duration = Duration::from_secs(5);
    let spawned = std::thread::Builder::new().name("resume-watch".into()).spawn(move || {
        let mut last = (Instant::now(), Boot::now());
        loop {
            std::thread::sleep(EVERY);
            let now = (Instant::now(), Boot::now());
            if slept(now.0 - last.0, now.1.saturating_duration_since(last.1)) {
                wake();
            }
            last = now;
        }
    });
    if let Err(e) = spawned {
        eprintln!("tempus: cannot watch for resume: {e}");
    }
}

/// The boot clock ran clearly further than the monotonic one: the PC was asleep.
fn slept(monotonic: Duration, boot: Duration) -> bool {
    boot.saturating_sub(monotonic) > Duration::from_secs(2)
}

#[cfg(test)]
mod tests {
    #[test]
    fn typed_left_counts_from_the_first_character() {
        let mut since = None;
        let limit = Duration::from_secs(60);
        assert_eq!(typed_left(&mut since, false, limit), None);
        assert!(typed_left(&mut since, true, limit).is_some_and(|l| l > Duration::from_secs(59)));
        since = Some(Boot::now() + Duration::ZERO);
        since = since.map(|b| Boot(b.0.saturating_sub(Duration::from_secs(61))));
        assert_eq!(typed_left(&mut since, true, limit), Some(Duration::ZERO));
        assert!(since.is_none());
        assert_eq!(typed_left(&mut since, false, limit), None);
    }

    use super::*;

    #[test]
    fn boot_clock_moves_forward() {
        let a = Boot::now();
        assert!(a.0 > Duration::ZERO);
        assert!(Boot::now() >= a);
        assert_eq!((a + Duration::from_secs(5)).saturating_duration_since(a), Duration::from_secs(5));
        assert_eq!(a.saturating_duration_since(a + Duration::from_secs(5)), Duration::ZERO);
        assert!(a.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn sleep_is_seen_from_the_two_clocks() {
        let s = Duration::from_secs;
        assert!(!slept(s(5), s(5)));
        assert!(!slept(s(5), Duration::from_millis(5_300)), "scheduling jitter is no sleep");
        assert!(slept(s(5), s(65)));
        assert!(!slept(s(5), s(4)));
    }
}
