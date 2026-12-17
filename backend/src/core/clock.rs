// SPDX-License-Identifier: GPL-3.0-or-later
// Additional terms under GPL section 7: see ADDITIONAL-TERMS.md

//! The one clock of hardware code: monotonic time, and the time spent suspended. Tests move a fake one by hand.
//! (Async waits of the core use tokio's time, which tests pause.)

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Monotonic time and time asleep; clones share a fake's time.
#[derive(Clone, Default)]
pub struct Clock(Option<Arc<Mutex<Fake>>>);

#[derive(Default)]
struct Fake {
    now: Duration,
    suspended: Option<Duration>,
}

impl Clock {
    /// The system's.
    pub fn real() -> Self {
        Self(None)
    }

    /// A clock that stands still at 1000 s until [`Clock::advance`] or [`Clock::sleep`].
    #[cfg(test)]
    pub fn fake() -> Self {
        Self(Some(Arc::new(Mutex::new(Fake {
            now: Duration::from_secs(1000),
            suspended: Some(Duration::ZERO),
        }))))
    }

    fn lock(fake: &Mutex<Fake>) -> std::sync::MutexGuard<'_, Fake> {
        fake.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Monotonic time since some fixed moment (it does not run while the console sleeps).
    pub fn now(&self) -> Duration {
        static START: OnceLock<Instant> = OnceLock::new();
        match &self.0 {
            Some(fake) => Self::lock(fake).now,
            None => START.get_or_init(Instant::now).elapsed(),
        }
    }

    /// CLOCK_BOOTTIME - CLOCK_MONOTONIC: grows by the time spent suspended. `None`: it cannot be read.
    pub fn suspended(&self) -> Option<Duration> {
        match &self.0 {
            Some(fake) => Self::lock(fake).suspended,
            None => system_suspended(),
        }
    }

    /// Whether a test moves it.
    pub fn is_fake(&self) -> bool {
        self.0.is_some()
    }

    /// In a thread: let this much time pass. A fake clock jumps, so a test never waits.
    pub fn wait(&self, time: Duration) {
        match self.is_fake() {
            true => self.advance(time),
            false => std::thread::sleep(time),
        }
    }

    /// A fake clock only: time passes.
    pub fn advance(&self, by: Duration) {
        if let Some(fake) = &self.0 {
            Self::lock(fake).now += by;
        }
    }

    /// A fake clock only: the console slept until this much suspend in all; `None`: the clock cannot be read.
    #[cfg(test)]
    pub fn sleep_until(&self, suspended: Option<Duration>) {
        if let Some(fake) = &self.0 {
            Self::lock(fake).suspended = suspended;
        }
    }
}

#[cfg(target_os = "linux")]
fn system_suspended() -> Option<Duration> {
    use nix::time::{ClockId, clock_gettime};
    let awake = Duration::from(clock_gettime(ClockId::CLOCK_MONOTONIC).ok()?);
    let all = Duration::from(clock_gettime(ClockId::CLOCK_BOOTTIME).ok()?);
    Some(all.saturating_sub(awake))
}

#[cfg(not(target_os = "linux"))]
fn system_suspended() -> Option<Duration> {
    None
}

/// Says whether the console slept (a second at least) since it was asked last; an unreadable clock keeps the baseline.
pub struct ResumeWatch {
    clock: Clock,
    last: Option<Duration>,
}

impl ResumeWatch {
    /// The baseline is now.
    pub fn new(clock: &Clock) -> Self {
        Self {
            clock: clock.clone(),
            last: clock.suspended(),
        }
    }

    /// Whether it slept since the last call.
    pub fn resumed(&mut self) -> bool {
        let Some(current) = self.clock.suspended() else {
            return false;
        };
        let previous = self.last.replace(current);
        previous.is_some_and(|p| current.saturating_sub(p) >= Duration::from_secs(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wake_is_reported_once_and_an_unreadable_clock_keeps_the_baseline() {
        let clock = Clock::fake();
        let mut watch = ResumeWatch::new(&clock);
        let mut asleep = |ms: Option<u64>| {
            clock.sleep_until(ms.map(Duration::from_millis));
            watch.resumed()
        };
        assert!(!asleep(Some(0)));
        assert!(!asleep(Some(900)));
        assert!(asleep(Some(30_900)));
        assert!(!asleep(Some(30_900)));
        assert!(!asleep(None));
        assert!(asleep(Some(90_000)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_system_can_tell_the_time_spent_suspended() {
        assert!(Clock::real().suspended().is_some());
        assert!(Clock::real().now() <= Clock::real().now());
    }
}
