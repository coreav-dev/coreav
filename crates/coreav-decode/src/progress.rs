//! The time in which work finished nothing (`docs/design/transcode.md`,
//! "Limits").

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use crate::{Error, ErrorKind, after};

/// How often the time that counts is added up at least.
const TICK: Duration = Duration::from_millis(100);

/// The most that is added at once. More has passed when this process did not
/// run (stopped, or its container frozen).
const LONGEST_TICK: Duration = Duration::from_secs(1);

/// The time since a step of the output last finished something.
///
/// One clock is for steps that wait one at a time: waits that two threads leave
/// out at once ([`Self::leave_out`]) are both taken off, so together they can
/// give back more time than passed.
#[derive(Clone, Debug)]
pub struct Progress(Arc<Clock>);

#[derive(Debug)]
struct Clock {
    patience: Duration,
    time: Mutex<Time>,
}

#[derive(Debug)]
struct Time {
    /// What counts since the last progress.
    idle: Duration,
    /// What counted in all.
    counted: Duration,
    /// Until when the time is added up.
    until: Instant,
}

impl Progress {
    /// A clock that ends the work after `patience` without progress.
    pub fn new(patience: Duration) -> std::io::Result<Self> {
        let clock = Arc::new(Clock {
            patience,
            time: Mutex::new(Time {
                idle: Duration::ZERO,
                counted: Duration::ZERO,
                until: Instant::now(),
            }),
        });
        let counted = Arc::downgrade(&clock);
        std::thread::Builder::new()
            .name("coreav-progress".into())
            .spawn(move || count(&counted))?;
        Ok(Self(clock))
    }

    /// Records that a step finished something.
    pub fn moved(&self) {
        self.0.time().idle = Duration::ZERO;
    }

    /// Leaves out the part of the time that `work` takes which it returns: that
    /// went to something else. Time that didn't count stays that way.
    pub fn leave_out(&self, work: impl FnOnce() -> Duration) {
        let before = self.0.time().counted;
        let waited = work();
        let mut time = self.0.time();
        let waited = waited.min(time.counted.saturating_sub(before));
        time.idle = time.idle.saturating_sub(waited);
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
        self.0.patience.saturating_sub(self.0.time().idle)
    }

    /// When this ends the work if nothing finishes from now on, or `None` once
    /// it has. The time and what is left of it are read at one moment.
    pub fn deadline(&self) -> Option<Instant> {
        let time = self.0.time();
        let left = self.0.patience.saturating_sub(time.idle);
        (!left.is_zero()).then(|| after(time.until, left))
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
    loop {
        std::thread::sleep(TICK);
        let Some(clock) = clock.upgrade() else {
            return;
        };
        drop(clock.time());
    }
}

impl Clock {
    /// The time, added up until now.
    fn time(&self) -> MutexGuard<'_, Time> {
        let mut time = self.time.lock().unwrap_or_else(PoisonError::into_inner);
        time.pass(Instant::now());
        time
    }
}

impl Time {
    /// Adds up the time until `now`, unless a clock that stepped back gave it.
    fn pass(&mut self, now: Instant) {
        let passed = now.saturating_duration_since(self.until);
        self.until = self.until.max(now);
        self.add(passed);
    }

    fn add(&mut self, passed: Duration) {
        let counted = passed.min(LONGEST_TICK);
        self.counted = self.counted.saturating_add(counted);
        self.idle = self.idle.saturating_add(counted);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_finished_step_and_time_left_out_give_time_back() {
        let progress = Progress::new(Duration::from_secs(5)).unwrap();
        let seconds = |count| {
            for _ in 0..count {
                progress.0.time().add(Duration::from_secs(1));
            }
        };
        seconds(1);
        progress.leave_out(|| {
            seconds(4);
            assert!(progress.left().is_zero());
            Duration::from_secs(4)
        });
        let left = progress.left();
        assert!(left > Duration::from_secs(2) && left <= Duration::from_secs(4));
        // Of two hours in which the process was stopped, a second counted.
        progress.leave_out(|| {
            let stopped = Duration::from_secs(7200);
            progress.0.time().add(stopped);
            stopped
        });
        let left = progress.left();
        assert!(left > Duration::from_secs(2) && left <= Duration::from_secs(4));
        progress.clone().moved();
        assert!(progress.left() > Duration::from_secs(4));
    }

    #[test]
    fn short_waits_are_left_out_whole() {
        let started = Instant::now();
        let progress = Progress::new(Duration::from_secs(60)).unwrap();
        let mut waited = Duration::ZERO;
        for _ in 0..20 {
            progress.leave_out(|| {
                let began = Instant::now();
                std::thread::sleep(Duration::from_millis(30));
                let took = began.elapsed();
                waited += took;
                took
            });
        }
        let idle = progress.patience() - progress.left();
        let worked = started.elapsed() - waited;
        assert!(idle <= worked, "{idle:?} of {worked:?}");
    }

    #[test]
    fn each_look_sees_the_time_until_now() {
        for _ in 0..5 {
            let progress = Progress::new(Duration::from_secs(60)).unwrap();
            let started = Instant::now();
            std::thread::sleep(Duration::from_millis(30));
            let worked = started.elapsed();
            let idle = progress.patience() - progress.left();
            assert!(idle >= worked, "{idle:?} of {worked:?}");
            std::thread::sleep(Duration::from_millis(30));
            let moved = Instant::now();
            progress.moved();
            std::thread::sleep(Duration::from_millis(150));
            let idle = progress.patience() - progress.left();
            assert!(idle <= moved.elapsed(), "{idle:?} of {:?}", moved.elapsed());
        }
    }

    #[test]
    fn no_time_counts_twice_after_a_step_back() {
        let start = Instant::now();
        let mut time = Time {
            idle: Duration::ZERO,
            counted: Duration::ZERO,
            until: start,
        };
        for millis in [100, 40, 100, 130] {
            time.pass(start + Duration::from_millis(millis));
        }
        assert_eq!(time.idle, Duration::from_millis(130));
        assert_eq!(time.counted, Duration::from_millis(130));
    }

    #[test]
    fn a_deadline_is_what_is_left_until_there_is_nothing() {
        let progress = Progress::new(Duration::from_secs(60)).unwrap();
        let before = Instant::now();
        std::thread::sleep(Duration::from_millis(30));
        let deadline = progress.deadline().unwrap();
        assert!(deadline <= before + progress.patience());
        assert!(deadline >= before + Duration::from_secs(59));
        progress.0.time().idle = Duration::from_secs(60);
        assert_eq!(progress.deadline(), None);
    }

    #[test]
    fn time_in_which_the_process_does_not_run_counts_for_one_tick_at_most() {
        let progress = Progress::new(Duration::from_secs(5)).unwrap();
        progress.0.time().add(Duration::from_secs(7200));
        assert!(progress.left() > Duration::from_secs(3));
    }
}
