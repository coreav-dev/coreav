//! The time in which work finished nothing (`docs/design/transcode.md`,
//! "Limits").

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use crate::{Error, ErrorKind};

/// How often the time that counts is added up.
const TICK: Duration = Duration::from_millis(100);

/// The most that counts from one tick to the next. More has passed when this
/// process did not run (stopped, or its container frozen).
const LONGEST_TICK: Duration = Duration::from_secs(1);

/// The time since a step of the output last finished something.
#[derive(Clone, Debug)]
pub struct Progress(Arc<Clock>);

#[derive(Debug)]
struct Clock {
    patience: Duration,
    /// Milliseconds that count since the last progress.
    idle: AtomicU64,
}

impl Progress {
    /// A clock that ends the work after `patience` without progress.
    pub fn new(patience: Duration) -> std::io::Result<Self> {
        let clock = Arc::new(Clock {
            patience,
            idle: AtomicU64::new(0),
        });
        let counted = Arc::downgrade(&clock);
        std::thread::Builder::new()
            .name("coreav-progress".into())
            .spawn(move || count(&counted))?;
        Ok(Self(clock))
    }

    /// Records that a step finished something.
    pub fn moved(&self) {
        self.0.idle.store(0, Ordering::Relaxed);
    }

    /// Leaves out `waited`, which went to something else than the work.
    pub fn leave_out(&self, waited: Duration) {
        let waited = u64::try_from(waited.as_millis()).unwrap_or(u64::MAX);
        let mut idle = self.0.idle.load(Ordering::Relaxed);
        while let Err(now) = self.0.idle.compare_exchange_weak(
            idle,
            idle.saturating_sub(waited),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            idle = now;
        }
    }

    /// How long nothing may finish.
    pub fn patience(&self) -> Duration {
        self.0.patience
    }

    /// The error of work that this ended.
    pub fn error(&self) -> Error {
        Error::new(
            ErrorKind::Timeout,
            format!("no progress for {} seconds", self.0.patience.as_secs()),
        )
    }

    /// How long nothing may finish from now on.
    pub fn left(&self) -> Duration {
        let idle = Duration::from_millis(self.0.idle.load(Ordering::Relaxed));
        self.0.patience.saturating_sub(idle)
    }
}

impl PartialEq for Progress {
    /// The same clock.
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Progress {}

/// Adds up the time that counts until the clock's last owner is gone.
fn count(clock: &Weak<Clock>) {
    let mut before = Instant::now();
    loop {
        std::thread::sleep(TICK);
        let Some(clock) = clock.upgrade() else {
            return;
        };
        let now = Instant::now();
        clock.add(now.saturating_duration_since(before));
        before = now;
    }
}

impl Clock {
    fn add(&self, passed: Duration) {
        let counted = passed.min(LONGEST_TICK).as_millis();
        let counted = u64::try_from(counted).unwrap_or(u64::MAX);
        self.idle.fetch_add(counted, Ordering::Relaxed);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_finished_step_and_time_left_out_give_time_back() {
        let progress = Progress::new(Duration::from_secs(5)).unwrap();
        for _ in 0..5 {
            progress.0.add(Duration::from_secs(1));
        }
        assert!(progress.left().is_zero());
        progress.leave_out(Duration::from_secs(4));
        let left = progress.left();
        assert!(left > Duration::from_secs(2) && left <= Duration::from_secs(4));
        progress.clone().moved();
        assert!(progress.left() > Duration::from_secs(4));
    }

    #[test]
    fn time_in_which_the_process_does_not_run_counts_for_one_tick_at_most() {
        let progress = Progress::new(Duration::from_secs(5)).unwrap();
        progress.0.add(Duration::from_secs(7200));
        assert!(progress.left() > Duration::from_secs(3));
    }
}
