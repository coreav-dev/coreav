#![forbid(unsafe_code)]

use crate::{Error, Result};
use std::sync::{Mutex, OnceLock, mpsc};

pub(crate) fn fill<T: Send + Sync, W: Default>(
    width: usize,
    height: usize,
    threads: usize,
    compute: impl Fn(&mut W, usize, &[OnceLock<T>]) -> Result<()> + Sync,
    mut consume: impl FnMut(usize, &[OnceLock<T>]) -> Result<()>,
    prepare: impl Fn(&[OnceLock<T>]) -> Result<()> + Sync,
) -> Result<Vec<OnceLock<T>>> {
    if width == 0 || height == 0 || threads == 0 {
        return Err(Error::Internal);
    }
    let len = width.checked_mul(height).ok_or(Error::Internal)?;
    let mut table = Vec::new();
    table
        .try_reserve_exact(len)
        .map_err(|_| Error::Allocation)?;
    table.resize_with(len, OnceLock::new);
    let workers = threads.min(height).min(width.div_ceil(2));
    if workers == 1 {
        return std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut workspace = W::default();
            for address in 0..table.len() {
                compute(&mut workspace, address, &table)?;
            }
            for row in 0..height {
                consume(row, &table)?;
                prepare(&table)?;
            }
            Ok(table)
        }))
        .unwrap_or(Err(Error::Internal));
    }
    let mut progress = Vec::new();
    progress
        .try_reserve_exact(height)
        .map_err(|_| Error::Allocation)?;
    for _ in 0..height {
        let (sender, receiver) = mpsc::sync_channel::<Result<usize>>(width);
        progress.push((sender, Mutex::new(receiver)));
    }
    let mut outcomes = Vec::new();
    outcomes
        .try_reserve_exact(height)
        .map_err(|_| Error::Allocation)?;
    outcomes.resize_with(height, OnceLock::new);
    let next_row = std::sync::atomic::AtomicUsize::new(0);
    let (complete, completed) = mpsc::sync_channel(height);
    let preparation_error = OnceLock::new();
    let prepare_ready = || {
        if preparation_error.get().is_none() {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| prepare(&table)))
                .unwrap_or(Err(Error::Internal));
            if let Err(error) = result {
                let _ = preparation_error.set(error);
            }
        }
    };
    let work = |complete: mpsc::SyncSender<()>| {
        let mut workspace = W::default();
        loop {
            let row = next_row.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if row >= height {
                break;
            }
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
                    let top = if row == 0 {
                        None
                    } else {
                        Some(
                            progress
                                .get(row - 1)
                                .ok_or(Error::Internal)?
                                .1
                                .lock()
                                .map_err(|_| Error::Internal)?,
                        )
                    };
                    let mut preceding = 0;
                    for x in 0..width {
                        if let Some(top) = &top {
                            while preceding < (x + 2).min(width) {
                                preceding = top.recv().map_err(|_| Error::Internal)??;
                            }
                        }
                        let address = row * width + x;
                        compute(&mut workspace, address, &table)?;
                        if row + 1 < height {
                            progress
                                .get(row)
                                .ok_or(Error::Internal)?
                                .0
                                .send(Ok(x + 1))
                                .map_err(|_| Error::Internal)?;
                        }
                    }
                    Ok(())
                }))
                .unwrap_or(Err(Error::Internal));
            if let Err(error) = result {
                if let Some((sender, _)) = progress.get(row) {
                    let _ = sender.send(Err(error));
                }
            }
            if let Some(outcome) = outcomes.get(row) {
                let _ = outcome.set(result);
            }
            let _ = complete.send(());
            if result.is_ok() {
                prepare_ready();
            }
        }
    };
    std::thread::scope(|scope| -> Result<()> {
        let mut handles = Vec::new();
        handles
            .try_reserve_exact(workers)
            .map_err(|_| Error::Allocation)?;
        for _ in 0..workers {
            let complete = complete.clone();
            #[cfg(test)]
            let handle = if tests::SPAWN_LIMIT.with(|limit| handles.len() >= limit.get()) {
                Err(std::io::Error::other("injected thread start refusal"))
            } else {
                std::thread::Builder::new().spawn_scoped(scope, move || work(complete))
            };
            #[cfg(not(test))]
            let handle = std::thread::Builder::new().spawn_scoped(scope, move || work(complete));
            match handle {
                Ok(handle) => handles.push(handle),
                Err(_) => break,
            }
        }
        if handles.is_empty() {
            work(complete.clone());
        }
        drop(complete);
        let mut consumed = Ok(());
        for (row, outcome) in outcomes.iter().enumerate() {
            while outcome.get().is_none() {
                if completed.recv().is_err() {
                    consumed = Err(Error::Internal);
                    break;
                }
            }
            if consumed.is_ok() && matches!(outcome.get(), Some(Ok(()))) {
                consumed =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| consume(row, &table)))
                        .unwrap_or(Err(Error::Internal));
                if consumed.is_ok() {
                    prepare_ready();
                }
            } else if consumed.is_ok() {
                consumed = Err(Error::Internal);
            }
        }
        let mut joined = Ok(());
        for handle in handles {
            if handle.join().is_err() {
                joined = Err(Error::Internal);
            }
        }
        for outcome in &outcomes {
            (*outcome.get().ok_or(Error::Internal)?)?;
        }
        joined?;
        consumed?;
        preparation_error.get().copied().map_or(Ok(()), Err)
    })?;
    Ok(table)
}

#[cfg(test)]
fn run<T: Send + Sync>(
    width: usize,
    height: usize,
    threads: usize,
    compute: impl Fn(usize, &[OnceLock<T>]) -> Result<T> + Sync,
) -> Result<Vec<OnceLock<T>>> {
    fill(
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
            let table = fill(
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
                        let result = fill(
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
            let table = fill(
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
                        let result = fill(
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
}
