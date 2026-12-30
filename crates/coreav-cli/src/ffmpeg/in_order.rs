//! Work on worker threads whose results are taken in the order it was given.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use super::writer::Held;

/// Runs `work` on at most `most` threads, which start as jobs come, or on the
/// caller's own thread when `most` is 0 or no thread can start.
pub(super) struct InOrder<J, R> {
    work: fn(J) -> R,
    most: usize,
    budget: u64,
    waiting: VecDeque<(Receiver<R>, u64)>,
    bytes: u64,
    shared: Arc<Shared<J, R>>,
    workers: Vec<JoinHandle<()>>,
}

struct Shared<J, R> {
    state: Mutex<State<J, R>>,
    changed: Condvar,
}

struct State<J, R> {
    jobs: VecDeque<(J, SyncSender<R>)>,
    ended: bool,
}

impl<J: Send + 'static, R: Send + 'static> InOrder<J, R> {
    /// `budget` limits the bytes of the jobs that wait, as [`Self::give`]
    /// counts them.
    pub(super) fn new(work: fn(J) -> R, most: usize, budget: u64) -> Self {
        let state = State {
            jobs: VecDeque::new(),
            ended: false,
        };
        Self {
            work,
            most,
            budget,
            waiting: VecDeque::new(),
            bytes: 0,
            shared: Arc::new(Shared {
                state: Mutex::new(state),
                changed: Condvar::new(),
            }),
            workers: Vec::new(),
        }
    }

    /// Whether a result must be taken before a job of `bytes` is given: one
    /// job for each thread and one more may wait, or a single larger one. The
    /// `taken` results that are still in use count as jobs. If they alone take
    /// the bytes, one of them must be done with first.
    pub(super) fn full(&self, bytes: u64, taken: Held) -> bool {
        let used = self.bytes.saturating_add(taken.bytes);
        !self.waiting.is_empty() && self.waiting.len().saturating_add(taken.items) > self.most
            || used > 0 && used.saturating_add(bytes) > self.budget
    }

    /// Whether jobs run on the caller's own thread.
    pub(super) fn runs_here(&self) -> bool {
        self.most == 0
    }

    pub(super) fn give(&mut self, job: J, bytes: u64) {
        let (done, result) = mpsc::sync_channel(1);
        self.waiting.push_back((result, bytes));
        self.bytes = self.bytes.saturating_add(bytes);
        if self.workers.len() < self.most {
            let (work, shared) = (self.work, Arc::clone(&self.shared));
            let worker = std::thread::Builder::new()
                .name("coreav-image".into())
                .spawn(move || shared.run(work));
            self.workers.extend(worker);
        }
        if self.workers.is_empty() {
            let _ = done.send((self.work)(job));
        } else {
            self.shared.lock().jobs.push_back((job, done));
            self.shared.changed.notify_one();
        }
    }

    /// The result of the job given first, or `None` when nothing waits or,
    /// without `wait`, when it isn't ready. `Some(None)` is a job whose
    /// thread failed.
    pub(super) fn take(&mut self, wait: bool) -> Option<Option<R>> {
        let (result, bytes) = self.waiting.front()?;
        let result = if wait {
            result.recv().ok()
        } else {
            match result.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Disconnected) => None,
                Err(TryRecvError::Empty) => return None,
            }
        };
        self.bytes = self.bytes.saturating_sub(*bytes);
        self.waiting.pop_front();
        Some(result)
    }
}

impl<J, R> InOrder<J, R> {
    /// Forgets every job, without starting those that no thread has.
    pub(super) fn clear(&mut self) {
        self.waiting.clear();
        self.bytes = 0;
        self.shared.lock().jobs.clear();
    }
}

impl<J, R> Drop for InOrder<J, R> {
    fn drop(&mut self) {
        self.clear();
        self.shared.lock().ended = true;
        self.shared.changed.notify_all();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

impl<J, R> Shared<J, R> {
    fn lock(&self) -> MutexGuard<'_, State<J, R>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run(&self, work: fn(J) -> R) {
        loop {
            let mut state = self.lock();
            let (job, done) = loop {
                if let Some(given) = state.jobs.pop_front() {
                    break given;
                }
                if state.ended {
                    return;
                }
                state = (self.changed.wait(state)).unwrap_or_else(PoisonError::into_inner);
            };
            drop(state);
            let _ = done.send(work(job));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::{self, ThreadId};
    use std::time::Duration;

    fn slower_first(n: u64) -> (u64, ThreadId) {
        thread::sleep(Duration::from_millis(20u64.saturating_sub(n * 5)));
        (n, thread::current().id())
    }

    #[test]
    fn results_come_in_the_order_of_the_jobs() {
        for most in [0, 1, 2, 5] {
            let mut work = InOrder::new(slower_first, most, u64::MAX);
            let mut taken = Vec::new();
            for n in 0..20 {
                while work.full(1, Held::default()) {
                    taken.extend(work.take(true).flatten());
                }
                assert!(work.waiting.len() <= most, "{most} threads");
                work.give(n, 1);
                taken.extend(work.take(false).flatten());
            }
            assert!(work.workers.len() <= most);
            while let Some(result) = work.take(true) {
                taken.extend(result);
            }
            assert!(taken.iter().map(|(n, _)| *n).eq(0..20), "{most} threads");
            let here = thread::current().id();
            assert!(taken.iter().all(|(_, id)| (*id == here) == (most == 0)));
        }
    }

    #[test]
    fn the_bytes_that_wait_are_limited() {
        let mut work = InOrder::new(slower_first, 8, 100);
        assert!(!work.full(1000, Held::default()), "one job may always wait");
        work.give(1, 60);
        assert!(!work.full(40, Held::default()));
        assert!(work.full(41, Held::default()));
        work.give(2, 40);
        assert!(work.full(1, Held::default()));
        assert!(work.take(true).is_some());
        assert!(!work.full(60, Held::default()));
        work.clear();
        assert!(work.waiting.is_empty() && !work.full(1000, Held::default()));
    }

    #[test]
    fn results_in_use_take_the_place_of_jobs() {
        let held = |items| Held { items, bytes: 30 };
        let mut work = InOrder::new(slower_first, 2, 100);
        assert!(!work.full(1, held(2)), "one job may always wait");
        assert!(!work.full(70, held(1)) && work.full(71, held(1)));
        work.give(1, 1);
        assert!(!work.full(1, held(1)) && work.full(1, held(2)));
        assert!(!work.full(69, held(1)) && work.full(70, held(1)));
        work.give(2, 1);
        assert!(!work.full(1, Held::default()) && work.full(1, held(1)));
    }

    #[test]
    fn a_job_that_fails_has_no_result() {
        let mut work = InOrder::new(|n: u32| 6 / n, 2, u64::MAX);
        for n in [3, 0, 2] {
            work.give(n, 1);
        }
        let results: Vec<_> = std::iter::from_fn(|| work.take(true)).collect();
        assert_eq!(results, [Some(2), None, Some(3)]);
    }
}
