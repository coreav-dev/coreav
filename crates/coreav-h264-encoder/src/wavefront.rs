#![allow(unsafe_code)]

use crate::{Error, Result};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock, mpsc};

type Task = Box<dyn FnOnce() + Send + 'static>;
static POOL: Mutex<Vec<mpsc::Sender<Task>>> = Mutex::new(Vec::new());

struct Pooled {
    running: std::cell::RefCell<Vec<mpsc::Receiver<()>>>,
}

impl Drop for Pooled {
    fn drop(&mut self) {
        for done in self.running.borrow_mut().drain(..) {
            let _ = done.recv();
        }
    }
}

struct Handle;

impl Handle {
    fn join(self) -> std::result::Result<(), ()> {
        Ok(())
    }
}

fn pooled<T>(run: impl FnOnce(&Pooled) -> T) -> T {
    let scope = Pooled {
        running: std::cell::RefCell::new(Vec::new()),
    };
    run(&scope)
}

fn submit(
    scope: &Pooled,
    index: usize,
    task: impl FnOnce() + Send,
) -> std::io::Result<Handle> {
    let refused = || std::io::Error::other("pool");
    let mut pool = POOL.lock().map_err(|_| refused())?;
    if pool.len() <= index {
        let (sender, tasks) = mpsc::channel::<Task>();
        std::thread::Builder::new().spawn(move || {
            while let Ok(task) = tasks.recv() {
                task();
            }
        })?;
        pool.push(sender);
    }
    let (finished, done) = mpsc::channel();
    let task: Box<dyn FnOnce() + Send + '_> = Box::new(move || {
        task();
        let _ = finished.send(());
    });
    // SAFETY: `Pooled` waits for every task before the borrowed state ends.
    let task: Task = unsafe { std::mem::transmute(task) };
    pool.get(index).ok_or_else(refused)?.send(task).map_err(|_| refused())?;
    scope.running.borrow_mut().push(done);
    Ok(Handle)
}

/// How often a worker checks the row above it before it sleeps. A wait that
/// ends in sleep halves the checks of the worker's next wait, and one that
/// the checks end doubles them, so a worker whose upper row is not running
/// gives its CPU back sooner.
struct Spins(usize);

impl Spins {
    const MOST: usize = 1000;
    const LEAST: usize = 31;

    fn adapt(&mut self, slept: bool) {
        self.0 = if slept {
            (self.0 / 2).max(Self::LEAST)
        } else {
            (self.0 * 2).min(Self::MOST)
        };
    }
}

/// The completed entries of one row, which only the worker of the row below
/// waits for.
struct Progress {
    done: AtomicUsize,
    /// The count the row below sleeps for, or `AWAKE`.
    needed: AtomicUsize,
    lock: Mutex<()>,
    wake: Condvar,
}

impl Progress {
    /// A count above every row width: the row failed.
    const FAILED: usize = usize::MAX - 1;
    const AWAKE: usize = usize::MAX;

    fn new() -> Self {
        Self {
            done: AtomicUsize::new(0),
            needed: AtomicUsize::new(Self::AWAKE),
            lock: Mutex::new(()),
            wake: Condvar::new(),
        }
    }

    /// Publishes a count. The store and the load here and in [`Self::wait`]
    /// are sequentially consistent, so either this sees the sleeper's need
    /// or the sleeper sees this count before it sleeps.
    fn advance(&self, done: usize) {
        self.done.store(done, Ordering::SeqCst);
        if done >= self.needed.load(Ordering::SeqCst) {
            drop(self.lock.lock());
            self.wake.notify_one();
        }
    }

    /// The count once it reaches `need`: checked up to `spins` times, then
    /// slept for. Fails if the row failed.
    fn wait(&self, need: usize, spins: &mut Spins) -> Result<usize> {
        let mut done = self.done.load(Ordering::Acquire);
        if done < need {
            for _ in 0..spins.0 {
                std::hint::spin_loop();
                done = self.done.load(Ordering::Acquire);
                if done >= need {
                    break;
                }
            }
            spins.adapt(done < need);
        }
        if done < need {
            let mut guard = self.lock.lock().map_err(|_| Error::Internal)?;
            self.needed.store(need, Ordering::SeqCst);
            loop {
                done = self.done.load(Ordering::SeqCst);
                if done >= need {
                    break;
                }
                guard = self.wake.wait(guard).map_err(|_| Error::Internal)?;
            }
            self.needed.store(Self::AWAKE, Ordering::SeqCst);
        }
        if done == Self::FAILED {
            return Err(Error::Internal);
        }
        Ok(done)
    }
}

/// Fills `pictures` independent tables of `width` by `height` entries, each
/// entry computed after the one to its left and the two above it to the
/// right in its own table. Workers take rows from the pictures in turn, and
/// the caller consumes them in that order, so a row of one picture can run
/// while another picture waits on a dependency. Each picture's entries and
/// the first failure in picture order, then raster order, do not depend on
/// the worker count. Returns the tables of the pictures before the first
/// that failed, and that picture's failure. Every picture's table and the
/// shared scheduling state are reserved before any entry is computed; a
/// refused reservation fails the whole call with no table.
pub(crate) fn fill<T: Send + Sync, W: Default>(
    width: usize,
    height: usize,
    pictures: usize,
    threads: usize,
    compute: impl Fn(&mut W, usize, usize, &[OnceLock<T>]) -> Result<()> + Sync,
    consume: impl FnMut(usize, usize, &[OnceLock<T>]) -> Result<()>,
    prepare: impl Fn(usize, &[OnceLock<T>]) -> Result<()> + Sync,
) -> (Vec<Vec<OnceLock<T>>>, Result<()>) {
    let mut tables = Vec::new();
    match fill_tables(
        &mut tables,
        (width, height, pictures, threads),
        compute,
        consume,
        prepare,
    ) {
        Ok(()) => (tables, Ok(())),
        Err((picture, error)) => {
            tables.truncate(picture);
            (tables, Err(error))
        }
    }
}

/// [`fill`] into `tables`, failing with the index of the first picture that
/// failed.
fn fill_tables<T: Send + Sync, W: Default>(
    tables: &mut Vec<Vec<OnceLock<T>>>,
    (width, height, pictures, threads): (usize, usize, usize, usize),
    compute: impl Fn(&mut W, usize, usize, &[OnceLock<T>]) -> Result<()> + Sync,
    mut consume: impl FnMut(usize, usize, &[OnceLock<T>]) -> Result<()>,
    prepare: impl Fn(usize, &[OnceLock<T>]) -> Result<()> + Sync,
) -> std::result::Result<(), (usize, Error)> {
    let first = |error| (0, error);
    if width == 0 || height == 0 || pictures == 0 || threads == 0 {
        return Err(first(Error::Internal));
    }
    let len = width
        .checked_mul(height)
        .ok_or(Error::Internal)
        .map_err(first)?;
    let jobs = height
        .checked_mul(pictures)
        .ok_or(Error::Internal)
        .map_err(first)?;
    tables
        .try_reserve_exact(pictures)
        .map_err(|_| first(Error::Allocation))?;
    for _picture in 0..pictures {
        #[cfg(test)]
        if tests::TABLE_REFUSED.get() == Some(_picture) {
            return Err(first(Error::Allocation));
        }
        let mut table = Vec::new();
        table
            .try_reserve_exact(len)
            .map_err(|_| first(Error::Allocation))?;
        table.resize_with(len, OnceLock::new);
        tables.push(table);
    }
    let tables = &*tables;
    let workers = threads
        .min(jobs)
        .min(width.div_ceil(2).saturating_mul(pictures));
    if workers == 1 {
        let mut workspace = W::default();
        for (picture, table) in tables.iter().enumerate() {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                for address in 0..len {
                    compute(&mut workspace, picture, address, table)?;
                }
                for row in 0..height {
                    consume(picture, row, table)?;
                    prepare(picture, table)?;
                }
                Ok(())
            }))
            .unwrap_or(Err(Error::Internal))
            .map_err(|error| (picture, error))?;
        }
        return Ok(());
    }
    let job = |index: usize| (index % pictures, index / pictures);
    let at = |picture: usize, row: usize| picture * height + row;
    let mut progress = Vec::new();
    progress
        .try_reserve_exact(jobs)
        .map_err(|_| first(Error::Allocation))?;
    for _ in 0..jobs {
        progress.push(Progress::new());
    }
    let mut outcomes = Vec::new();
    outcomes
        .try_reserve_exact(jobs)
        .map_err(|_| first(Error::Allocation))?;
    outcomes.resize_with(jobs, OnceLock::new);
    let mut preparation_errors = Vec::new();
    preparation_errors
        .try_reserve_exact(pictures)
        .map_err(|_| first(Error::Allocation))?;
    preparation_errors.resize_with(pictures, OnceLock::new);
    let next_job = std::sync::atomic::AtomicUsize::new(0);
    let (complete, completed) = mpsc::sync_channel(jobs);
    let prepare_ready = |picture: usize| {
        let (Some(error), Some(table)) = (preparation_errors.get(picture), tables.get(picture))
        else {
            return;
        };
        if error.get().is_none() {
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| prepare(picture, table)))
                    .unwrap_or(Err(Error::Internal));
            if let Err(failure) = result {
                let _ = error.set(failure);
            }
        }
    };
    let work = |complete: mpsc::SyncSender<()>| {
        let mut workspace = W::default();
        let mut spins = Spins(Spins::MOST);
        loop {
            let index = next_job.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if index >= jobs {
                break;
            }
            let (picture, row) = job(index);
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
                    let table = tables.get(picture).ok_or(Error::Internal)?;
                    let top = if row == 0 {
                        None
                    } else {
                        Some(progress.get(at(picture, row - 1)).ok_or(Error::Internal)?)
                    };
                    let mut preceding = 0;
                    for x in 0..width {
                        if let Some(top) = &top {
                            let need = (x + 2).min(width);
                            if preceding < need {
                                preceding = top.wait(need, &mut spins)?;
                            }
                        }
                        compute(&mut workspace, picture, row * width + x, table)?;
                        if row + 1 < height {
                            progress
                                .get(at(picture, row))
                                .ok_or(Error::Internal)?
                                .advance(x + 1);
                        }
                    }
                    Ok(())
                }))
                .unwrap_or(Err(Error::Internal));
            if result.is_err() {
                if let Some(own) = progress.get(at(picture, row)) {
                    own.advance(Progress::FAILED);
                }
            }
            if let Some(outcome) = outcomes.get(at(picture, row)) {
                let _ = outcome.set(result);
            }
            let _ = complete.send(());
            if result.is_ok() {
                prepare_ready(picture);
            }
        }
    };
    let mut consumed = Vec::new();
    consumed
        .try_reserve_exact(pictures)
        .map_err(|_| first(Error::Allocation))?;
    consumed.resize(pictures, Ok(()));
    pooled(|scope| -> std::result::Result<(), (usize, Error)> {
        let mut handles = Vec::new();
        handles
            .try_reserve_exact(workers)
            .map_err(|_| first(Error::Allocation))?;
        for _ in 0..workers {
            let complete = complete.clone();
            let handle = submit(scope, handles.len(), move || work(complete));
            match handle {
                Ok(handle) => handles.push(handle),
                Err(_) => break,
            }
        }
        if handles.is_empty() {
            work(complete.clone());
        }
        drop(complete);
        for index in 0..jobs {
            let (picture, row) = job(index);
            let outcome = outcomes
                .get(at(picture, row))
                .ok_or(Error::Internal)
                .map_err(first)?;
            let state = consumed
                .get_mut(picture)
                .ok_or(Error::Internal)
                .map_err(first)?;
            while outcome.get().is_none() {
                if completed.recv().is_err() {
                    *state = Err(Error::Internal);
                    break;
                }
            }
            if state.is_ok() && matches!(outcome.get(), Some(Ok(()))) {
                let table = tables.get(picture).ok_or(Error::Internal).map_err(first)?;
                *state = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    consume(picture, row, table)
                }))
                .unwrap_or(Err(Error::Internal));
                if state.is_ok() {
                    prepare_ready(picture);
                }
            } else if state.is_ok() {
                *state = Err(Error::Internal);
            }
        }
        let mut joined = Ok(());
        for handle in handles {
            if handle.join().is_err() {
                joined = Err(Error::Internal);
            }
        }
        for picture in 0..pictures {
            let failed = |error| (picture, error);
            for row in 0..height {
                (*outcomes
                    .get(at(picture, row))
                    .and_then(OnceLock::get)
                    .ok_or(Error::Internal)
                    .map_err(failed)?)
                .map_err(failed)?;
            }
            joined.map_err(failed)?;
            (*consumed
                .get(picture)
                .ok_or(Error::Internal)
                .map_err(failed)?)
            .map_err(failed)?;
            if let Some(&error) = preparation_errors.get(picture).and_then(OnceLock::get) {
                return Err(failed(error));
            }
        }
        Ok(())
    })
}

#[cfg(test)]
fn one<T: Send + Sync, W: Default>(
    width: usize,
    height: usize,
    threads: usize,
    compute: impl Fn(&mut W, usize, &[OnceLock<T>]) -> Result<()> + Sync,
    mut consume: impl FnMut(usize, &[OnceLock<T>]) -> Result<()>,
    prepare: impl Fn(&[OnceLock<T>]) -> Result<()> + Sync,
) -> Result<Vec<OnceLock<T>>> {
    let mut tables = fill(
        width,
        height,
        1,
        threads,
        |workspace, _, address, table| compute(workspace, address, table),
        |_, row, table| consume(row, table),
        |_, table| prepare(table),
    );
    tables.1?;
    tables.0.pop().ok_or(Error::Internal)
}

#[cfg(test)]
fn run<T: Send + Sync>(
    width: usize,
    height: usize,
    threads: usize,
    compute: impl Fn(usize, &[OnceLock<T>]) -> Result<T> + Sync,
) -> Result<Vec<OnceLock<T>>> {
    one(
        width,
        height,
        threads,
        |_: &mut (), address, table| {
            table
                .get(address)
                .ok_or(Error::Internal)?
                .set(compute(address, table)?)
                .map_err(|_| Error::Internal)
        },
        |_, _| Ok(()),
        |_| Ok(()),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    std::thread_local! {
        pub(super) static SPAWN_LIMIT: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
        pub(super) static TABLE_REFUSED: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    }

    #[test]
    fn a_sleeping_row_wakes_for_the_count_it_needs_and_for_a_failure() {
        for (last, expected) in [(5, Ok(5)), (Progress::FAILED, Err(Error::Internal))] {
            let row = Progress::new();
            std::thread::scope(|scope| {
                let waiter = scope.spawn(|| row.wait(4, &mut Spins(Spins::MOST)));
                while row.needed.load(Ordering::SeqCst) != 4 {
                    std::thread::yield_now();
                }
                row.advance(3);
                std::thread::sleep(std::time::Duration::from_millis(20));
                assert!(!waiter.is_finished());
                row.advance(last);
                assert_eq!(waiter.join().unwrap(), expected);
            });
            assert_eq!(row.needed.load(Ordering::SeqCst), Progress::AWAKE);
        }
    }

    #[test]
    fn checks_shrink_after_sleeping_and_grow_back_after_a_count_they_saw() {
        let row = Progress::new();
        row.advance(2);
        let mut spins = Spins(Spins::MOST);
        assert_eq!(row.wait(2, &mut spins), Ok(2));
        assert_eq!(spins.0, Spins::MOST);
        for _ in 0..10 {
            spins.adapt(true);
        }
        assert_eq!(spins.0, Spins::LEAST);
        spins.adapt(false);
        assert_eq!(spins.0, 2 * Spins::LEAST);
        for _ in 0..10 {
            spins.adapt(false);
        }
        assert_eq!(spins.0, Spins::MOST);
    }

    #[test]
    fn preparation_uses_existing_workers_and_the_ordered_caller() {
        for threads in [2, 3, 8] {
            let caller = std::thread::current().id();
            let compute_threads = Mutex::new(std::collections::HashSet::new());
            let prepare_threads = Mutex::new(std::collections::HashSet::new());
            let first = std::sync::atomic::AtomicBool::new(true);
            let (entered, started) = mpsc::sync_channel(1);
            let (release, released) = mpsc::sync_channel(1);
            let released = Mutex::new(released);
            let table = one(
                12,
                8,
                threads,
                |_: &mut (), address, table| {
                    compute_threads
                        .lock()
                        .unwrap()
                        .insert(std::thread::current().id());
                    table[address].set(address).map_err(|_| Error::Internal)
                },
                |row, _| {
                    if row == 0 {
                        started
                            .recv_timeout(std::time::Duration::from_secs(5))
                            .unwrap();
                        release.send(()).unwrap();
                    }
                    Ok(())
                },
                |table| {
                    let current = std::thread::current().id();
                    prepare_threads.lock().unwrap().insert(current);
                    if current != caller && first.swap(false, Ordering::Relaxed) {
                        entered.send(()).unwrap();
                        released
                            .lock()
                            .unwrap()
                            .recv_timeout(std::time::Duration::from_secs(5))
                            .unwrap();
                    }
                    for row in 0..8 {
                        if table[(row + 1) * 12 - 1].get().is_some() {
                            for (address, slot) in
                                table.iter().enumerate().take((row + 1) * 12).skip(row * 12)
                            {
                                assert_eq!(slot.get(), Some(&address));
                            }
                        }
                    }
                    Ok(())
                },
            )
            .unwrap();
            assert!(table.iter().all(|value| value.get().is_some()));
            let compute_threads = compute_threads.into_inner().unwrap();
            let prepare_threads = prepare_threads.into_inner().unwrap();
            assert!(compute_threads.len() <= threads);
            assert!(!compute_threads.contains(&caller));
            assert!(prepare_threads.contains(&caller));
            assert!(prepare_threads.iter().any(|thread| *thread != caller));
            assert!(
                prepare_threads
                    .iter()
                    .all(|thread| *thread == caller || compute_threads.contains(thread))
            );
        }
    }

    #[test]
    fn preparation_failures_finish_decisions_and_keep_raster_error_precedence() {
        struct Active<'a>(&'a AtomicUsize);
        impl Drop for Active<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        for threads in [1, 2, 8] {
            for limit in [0, 1, 2, usize::MAX] {
                for unwind in [false, true] {
                    for decision_failure in [false, true] {
                        let previous = SPAWN_LIMIT.with(|value| value.replace(limit));
                        let calls = AtomicUsize::new(0);
                        let active = AtomicUsize::new(0);
                        let result = one(
                            12,
                            8,
                            threads,
                            |_: &mut (), address, table| {
                                calls.fetch_add(1, Ordering::Relaxed);
                                if decision_failure && address == 95 {
                                    return Err(Error::Coefficient);
                                }
                                table[address].set(address).map_err(|_| Error::Internal)
                            },
                            |_, _| Ok(()),
                            |_| {
                                active.fetch_add(1, Ordering::Relaxed);
                                let _active = Active(&active);
                                if unwind {
                                    panic!("injected preparation unwind");
                                }
                                Err(Error::Syntax)
                            },
                        );
                        SPAWN_LIMIT.with(|value| value.set(previous));
                        assert_eq!(
                            result.err(),
                            Some(if decision_failure {
                                Error::Coefficient
                            } else if unwind {
                                Error::Internal
                            } else {
                                Error::Syntax
                            })
                        );
                        assert_eq!(calls.load(Ordering::Relaxed), 96);
                        assert_eq!(active.load(Ordering::Relaxed), 0);
                    }
                }
            }
        }
    }

    #[test]
    fn caller_consumes_ordered_rows_before_later_decisions_finish() {
        for threads in [2, 3, 8] {
            let width = 12;
            let (consumed, ready) = mpsc::sync_channel(1);
            let ready = Mutex::new(ready);
            let mut rows = Vec::new();
            let table = one(
                width,
                8,
                threads,
                |_: &mut (), address, table| {
                    if address == width {
                        ready
                            .lock()
                            .unwrap()
                            .recv_timeout(std::time::Duration::from_secs(5))
                            .unwrap();
                    }
                    table[address].set(address).map_err(|_| Error::Internal)
                },
                |row, table| {
                    assert_eq!(row, rows.len());
                    rows.push(row);
                    for (address, slot) in table
                        .iter()
                        .enumerate()
                        .take((row + 1) * width)
                        .skip(row * width)
                    {
                        assert_eq!(slot.get(), Some(&address));
                    }
                    if row == 0 {
                        assert!(table[width].get().is_none());
                        consumed.send(()).unwrap();
                    }
                    Ok(())
                },
                |_| Ok(()),
            )
            .unwrap();
            assert_eq!(rows, (0..8).collect::<Vec<_>>());
            for (address, slot) in table.iter().enumerate() {
                assert_eq!(slot.get(), Some(&address));
            }
        }
    }

    #[test]
    fn consumer_failures_finish_decisions_and_keep_raster_error_precedence() {
        for threads in [1, 2, 3, 8] {
            for limit in [0, 1, 2, usize::MAX] {
                for unwind in [false, true] {
                    for decision_failure in [None, Some(11), Some(29), Some(95)] {
                        let previous = SPAWN_LIMIT.with(|value| value.replace(limit));
                        let calls = AtomicUsize::new(0);
                        let mut consumed = 0;
                        let result = one(
                            12,
                            8,
                            threads,
                            |_: &mut (), address, table| {
                                calls.fetch_add(1, Ordering::Relaxed);
                                if Some(address) == decision_failure {
                                    return Err(Error::Coefficient);
                                }
                                table[address].set(address).map_err(|_| Error::Internal)
                            },
                            |row, _| {
                                consumed += 1;
                                assert_eq!(row, 0);
                                if unwind {
                                    panic!("injected consumer unwind");
                                }
                                Err(Error::Syntax)
                            },
                            |_| Ok(()),
                        );
                        SPAWN_LIMIT.with(|value| value.set(previous));
                        assert_eq!(
                            result.err(),
                            Some(if decision_failure.is_some() {
                                Error::Coefficient
                            } else if unwind {
                                Error::Internal
                            } else {
                                Error::Syntax
                            })
                        );
                        if decision_failure.is_none() {
                            assert_eq!(consumed, 1);
                            assert_eq!(calls.load(Ordering::Relaxed), 96);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn one_worker_and_parallel_paths_report_the_same_compute_failures() {
        for (width, height) in [(1, 8), (2, 8), (12, 1), (12, 8)] {
            for threads in [1, 2, 3, 8] {
                for fail in [0, width * height / 2, width * height - 1] {
                    for unwind in [false, true] {
                        let result = run(width, height, threads, |address, _| {
                            if address == fail {
                                if unwind {
                                    panic!("injected compute unwind");
                                }
                                return Err(Error::Coefficient);
                            }
                            Ok(address)
                        });
                        assert_eq!(
                            result.err(),
                            Some(if unwind {
                                Error::Internal
                            } else {
                                Error::Coefficient
                            })
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn zero_and_partial_worker_start_failures_preserve_results_and_errors() {
        for limit in [0, 1, 2] {
            for fail in [None, Some(15)] {
                let previous = SPAWN_LIMIT.with(|value| value.replace(limit));
                let result = run(12, 8, 8, |address, _| {
                    if Some(address) == fail {
                        return Err(Error::Coefficient);
                    }
                    Ok(address)
                });
                SPAWN_LIMIT.with(|value| value.set(previous));
                if fail.is_some() {
                    assert_eq!(result.err(), Some(Error::Coefficient));
                } else {
                    assert_eq!(
                        result
                            .unwrap()
                            .iter()
                            .map(|slot| *slot.get().unwrap())
                            .collect::<Vec<_>>(),
                        (0..96).collect::<Vec<_>>()
                    );
                }
            }
        }
    }

    #[test]
    fn dependencies_are_published_before_dispatch_under_reordered_completions() {
        for (width, height) in [(1, 1), (1, 8), (2, 7), (3, 8), (12, 9)] {
            for threads in [1, 2, 3, 8] {
                let calls = AtomicUsize::new(0);
                let table = run(width, height, threads, |address, table| {
                    let (x, y) = (address % width, address / width);
                    let read = |at: usize| *table[at].get().unwrap();
                    let mut value = address;
                    if x != 0 {
                        value += read(address - 1);
                    }
                    if y != 0 {
                        value += read(address - width);
                        if x + 1 < width {
                            value += read(address - width + 1);
                        }
                    }
                    if address % 3 == 0 {
                        std::thread::yield_now();
                    }
                    calls.fetch_add(1, Ordering::Relaxed);
                    Ok(value % 1000)
                })
                .unwrap();
                assert_eq!(calls.load(Ordering::Relaxed), width * height);
                let mut expected = vec![0; width * height];
                for address in 0..expected.len() {
                    let (x, y) = (address % width, address / width);
                    let mut value = address;
                    if x != 0 {
                        value += expected[address - 1];
                    }
                    if y != 0 {
                        value += expected[address - width];
                        if x + 1 < width {
                            value += expected[address - width + 1];
                        }
                    }
                    expected[address] = value % 1000;
                }
                assert_eq!(
                    table.iter().map(|s| *s.get().unwrap()).collect::<Vec<_>>(),
                    expected
                );
            }
        }
    }

    #[test]
    fn earlier_rows_finish_before_selecting_the_first_raster_failure() {
        for threads in [1, 2, 3, 8] {
            let result = run(12, 8, threads, |address, _| {
                if address == 11 {
                    return Err(Error::Coefficient);
                }
                if address == 12 {
                    return Err(Error::MacroblockLimit);
                }
                if address < 11 {
                    std::thread::yield_now();
                }
                Ok(address)
            });
            assert!(matches!(result, Err(Error::Coefficient)));
        }
    }

    #[test]
    fn a_delayed_top_right_is_published_before_its_dependent_read() {
        let width = 8;
        let result = run(width, 3, 3, |address, table| {
            if address == 1 {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let (x, y) = (address % width, address / width);
            for dependency in [
                (x > 0).then(|| address - 1),
                (y > 0).then(|| address - width),
                (x > 0 && y > 0).then(|| address - width - 1),
                (y > 0 && x + 1 < width).then(|| address - width + 1),
            ]
            .into_iter()
            .flatten()
            {
                assert_eq!(table[dependency].get().copied(), Some(dependency));
            }
            Ok(address)
        });
        assert_eq!(result.unwrap().len(), width * 3);
    }

    #[test]
    fn worker_unwind_is_reported_without_stranding_other_workers() {
        let result = run(12, 8, 8, |address, _| {
            if address == 15 {
                panic!("injected worker unwind");
            }
            Ok(address)
        });
        assert!(matches!(result, Err(Error::Internal)));
        assert!(run(0, 8, 2, |_, _| Ok(())).is_err());
        assert!(run(8, 0, 2, |_, _| Ok(())).is_err());
        assert!(run(8, 8, 0, |_, _| Ok(())).is_err());
        assert!(run(usize::MAX, 2, 1, |_, _| Ok(())).is_err());
    }
    #[test]
    fn pictures_keep_their_own_dependencies_rows_and_failure_order() {
        type Failure = Option<(usize, usize, Error)>;
        let attempt = |pictures: usize, threads: usize, decision: Failure, consumer: Failure| {
            let consumed = Mutex::new(Vec::new());
            let result = fill(
                12,
                8,
                pictures,
                threads,
                |_: &mut (), picture, address, table: &[OnceLock<(usize, usize)>]| {
                    if let Some((p, a, error)) = decision {
                        if (p, a) == (picture, address) {
                            return Err(error);
                        }
                    }
                    let (x, y) = (address % 12, address / 12);
                    let mut needed = Vec::new();
                    if x > 0 {
                        needed.push(address - 1);
                    }
                    if y > 0 {
                        needed.push(address - 12);
                        needed.push((y - 1) * 12 + (x + 1).min(11));
                    }
                    for at in needed {
                        if table[at].get() != Some(&(picture, at)) {
                            return Err(Error::Internal);
                        }
                    }
                    table[address]
                        .set((picture, address))
                        .map_err(|_| Error::Internal)
                },
                |picture, row, table| {
                    assert!(
                        table[row * 12..(row + 1) * 12]
                            .iter()
                            .all(|c| c.get().is_some())
                    );
                    consumed.lock().unwrap().push((picture, row));
                    match consumer {
                        Some((p, r, error)) if (p, r) == (picture, row) => Err(error),
                        _ => Ok(()),
                    }
                },
                |_, _| Ok(()),
            );
            (result, consumed.into_inner().unwrap())
        };
        for pictures in [1, 2, 3] {
            for threads in [1, 2, 3, 8] {
                let (tables, consumed) = attempt(pictures, threads, None, None);
                tables.1.unwrap();
                let tables = tables.0;
                assert_eq!(tables.len(), pictures);
                for (picture, table) in tables.iter().enumerate() {
                    for (address, cell) in table.iter().enumerate() {
                        assert_eq!(cell.get(), Some(&(picture, address)));
                    }
                    let rows: Vec<_> = consumed
                        .iter()
                        .filter(|(p, _)| *p == picture)
                        .map(|&(_, row)| row)
                        .collect();
                    assert_eq!(rows, (0..8).collect::<Vec<_>>());
                }
                for (decision, consumer, expected, failed) in [
                    (
                        (1, 30, Error::Coefficient),
                        (0, 6, Error::Syntax),
                        Error::Syntax,
                        0,
                    ),
                    (
                        (1, 30, Error::Coefficient),
                        (2, 0, Error::Syntax),
                        Error::Coefficient,
                        1,
                    ),
                    (
                        (0, 95, Error::Limit),
                        (0, 7, Error::Syntax),
                        Error::Limit,
                        0,
                    ),
                    (
                        (2, 0, Error::Limit),
                        (1, 7, Error::Syntax),
                        Error::Syntax,
                        1,
                    ),
                ] {
                    if decision.0.max(consumer.0) >= pictures {
                        continue;
                    }
                    let ((tables, result), _) =
                        attempt(pictures, threads, Some(decision), Some(consumer));
                    assert_eq!(
                        (result, tables.len()),
                        (Err(expected), failed),
                        "{pictures} pictures, {threads} threads"
                    );
                    for (picture, table) in tables.iter().enumerate() {
                        for (address, cell) in table.iter().enumerate() {
                            assert_eq!(cell.get(), Some(&(picture, address)));
                        }
                    }
                }
            }
        }
    }
    #[derive(Clone, Copy, Debug)]
    enum Fault {
        Fail(Error),
        Unwind,
    }

    #[derive(Clone, Debug, Default)]
    struct Faults {
        decision: Vec<(usize, usize, Fault)>,
        consumer: Vec<(usize, usize, Fault)>,
        preparer: Option<(usize, usize, Error)>,
    }

    impl Fault {
        fn raise(self) -> Result<()> {
            match self {
                Fault::Fail(error) => Err(error),
                Fault::Unwind => panic!("injected fault"),
            }
        }

        fn error(self) -> Error {
            match self {
                Fault::Fail(error) => error,
                Fault::Unwind => Error::Internal,
            }
        }
    }

    impl Faults {
        /// The first failing picture and its failure: decisions in raster
        /// order, then entropy coding in row order, then reconstruction.
        fn expected(&self, pictures: usize) -> Option<(usize, Error)> {
            (0..pictures).find_map(|picture| {
                let first = |faults: &[(usize, usize, Fault)]| {
                    faults
                        .iter()
                        .filter(|f| f.0 == picture)
                        .min_by_key(|f| f.1)
                        .map(|f| f.2.error())
                };
                first(&self.decision)
                    .or_else(|| first(&self.consumer))
                    .or(self.preparer.filter(|f| f.0 == picture).map(|f| f.2))
                    .map(|error| (picture, error))
            })
        }
    }

    #[test]
    fn random_pictures_and_faults_keep_dependencies_order_and_the_first_failure() {
        let mut seed = 0x1234_5678_9abc_def1_u64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let errors = [
            Error::Limit,
            Error::Coefficient,
            Error::Syntax,
            Error::Allocation,
        ];
        for case in 0..120 {
            let (width, height, pictures) = (1 + next(9), 1 + next(9), 1 + next(4));
            let mut faults = Faults::default();
            let fault = |next: &mut dyn FnMut(usize) -> usize| {
                if next(5) == 0 {
                    Fault::Unwind
                } else {
                    Fault::Fail(errors[next(4)])
                }
            };
            if case % 4 == 1 || case % 4 == 3 {
                faults
                    .decision
                    .push((next(pictures), next(width * height), fault(&mut next)));
            }
            if case % 4 >= 2 {
                faults
                    .consumer
                    .push((next(pictures), next(height), fault(&mut next)));
            }
            if case % 8 == 4 && faults.consumer.iter().all(|f| f.0 != 0) {
                faults.preparer = Some((0, next(height), errors[next(4)]));
            }
            let expected = faults.expected(pictures);
            let mut reference = None;
            for threads in [1, 2, 3, 5, 8, 16] {
                let consumed = Mutex::new(Vec::new());
                let (tables, result) = fill(
                    width,
                    height,
                    pictures,
                    threads,
                    |_: &mut (), picture, address, table: &[OnceLock<(usize, usize)>]| {
                        if let Some(f) = faults
                            .decision
                            .iter()
                            .find(|f| (f.0, f.1) == (picture, address))
                        {
                            f.2.raise()?;
                        }
                        let (x, y) = (address % width, address / width);
                        let mut needed = Vec::new();
                        if x > 0 {
                            needed.push(address - 1);
                        }
                        if y > 0 {
                            needed.push(address - width);
                            needed.push((y - 1) * width + (x + 1).min(width - 1));
                        }
                        for at in needed {
                            assert_eq!(table[at].get(), Some(&(picture, at)));
                        }
                        table[address]
                            .set((picture, address))
                            .map_err(|_| Error::Internal)
                    },
                    |picture, row, table| {
                        assert!(
                            table[row * width..(row + 1) * width]
                                .iter()
                                .all(|c| c.get().is_some_and(|c| c.0 == picture))
                        );
                        consumed.lock().unwrap().push((picture, row));
                        match faults
                            .consumer
                            .iter()
                            .find(|f| (f.0, f.1) == (picture, row))
                        {
                            Some(f) => f.2.raise(),
                            None => Ok(()),
                        }
                    },
                    |picture, table| match faults.preparer {
                        Some((p, row, error))
                            if p == picture
                                && table[row * width..(row + 1) * width]
                                    .iter()
                                    .all(|c| c.get().is_some()) =>
                        {
                            Err(error)
                        }
                        _ => Ok(()),
                    },
                );
                let context = format!("case {case}, {threads} threads, {faults:?}");
                match expected {
                    Some((picture, error)) => {
                        assert_eq!((tables.len(), result), (picture, Err(error)), "{context}");
                    }
                    None => assert_eq!((tables.len(), result), (pictures, Ok(())), "{context}"),
                }
                for (picture, table) in tables.iter().enumerate() {
                    for (address, cell) in table.iter().enumerate() {
                        assert_eq!(cell.get(), Some(&(picture, address)), "{context}");
                    }
                }
                let consumed = consumed.into_inner().unwrap();
                for picture in 0..pictures {
                    let rows: Vec<_> = consumed
                        .iter()
                        .filter(|c| c.0 == picture)
                        .map(|c| c.1)
                        .collect();
                    assert_eq!(rows, (0..rows.len()).collect::<Vec<_>>(), "{context}");
                }
                let outcome = (tables.len(), result);
                assert_eq!(*reference.get_or_insert(outcome), outcome, "{context}");
            }
        }
    }
    #[test]
    fn a_refused_table_fails_every_picture_before_any_decision() {
        for threads in [1, 2, 3, 8] {
            for refused in 0..3 {
                let computed = AtomicUsize::new(0);
                let consumed = AtomicUsize::new(0);
                TABLE_REFUSED.set(Some(refused));
                let (tables, result) = fill(
                    12,
                    8,
                    3,
                    threads,
                    |_: &mut (), picture, address, table: &[OnceLock<(usize, usize)>]| {
                        computed.fetch_add(1, Ordering::Relaxed);
                        if (picture, address) == (0, 40) {
                            return Err(Error::Limit);
                        }
                        table[address]
                            .set((picture, address))
                            .map_err(|_| Error::Internal)
                    },
                    |_, _, _| {
                        consumed.fetch_add(1, Ordering::Relaxed);
                        Ok(())
                    },
                    |_, _| Ok(()),
                );
                TABLE_REFUSED.set(None);
                assert!(tables.is_empty());
                assert_eq!(result, Err(Error::Allocation));
                assert_eq!(computed.into_inner() + consumed.into_inner(), 0);
            }
        }
    }
}
