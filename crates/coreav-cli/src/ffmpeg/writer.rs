//! Writing on a thread of its own, so that a slow write holds up no other
//! work.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long writes to one reader took, seen from any thread.
#[derive(Default)]
pub(super) struct Clock(Mutex<(Duration, Option<Instant>)>);

impl Clock {
    fn state(&self) -> MutexGuard<'_, (Duration, Option<Instant>)> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `write`, whose time counts.
    pub(super) fn during<T>(&self, write: impl FnOnce() -> T) -> T {
        self.state().1 = Some(Instant::now());
        let result = write();
        let mut state = self.state();
        if let Some(since) = state.1.take() {
            state.0 = state.0.saturating_add(since.elapsed());
        }
        result
    }

    /// The time so far, with that of a write that still runs.
    fn spent(&self) -> Duration {
        let state = self.state();
        let running = state.1.map_or(Duration::ZERO, |since| since.elapsed());
        state.0.saturating_add(running)
    }
}

/// Gives `output` one item after another, on the caller's thread or on one
/// that starts with the first item. After an error no item is written.
pub(super) struct Writer<O, T, E> {
    work: fn(&mut O, T) -> Result<(), E>,
    apart: bool,
    ahead: bool,
    /// `None` while the thread has it.
    output: Option<O>,
    thread: Option<JoinHandle<()>>,
    shared: Arc<Shared<O, T, E>>,
    clock: Arc<Clock>,
    waited: Duration,
}

struct Shared<O, T, E> {
    state: Mutex<State<O, T, E>>,
    changed: Condvar,
}

struct State<O, T, E> {
    /// Here for the thread when it starts, and for the caller when it ends.
    output: Option<O>,
    next: Option<T>,
    /// The thread writes an item.
    busy: bool,
    /// No item comes after `next`.
    ended: bool,
    /// The thread takes no more items.
    stopped: bool,
    error: Option<E>,
}

impl<O, T, E> Shared<O, T, E> {
    fn lock(&self) -> MutexGuard<'_, State<O, T, E>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State<O, T, E>>) -> MutexGuard<'a, State<O, T, E>> {
        (self.changed.wait(state)).unwrap_or_else(PoisonError::into_inner)
    }

    fn run(&self, work: fn(&mut O, T) -> Result<(), E>) {
        // Also when `work` panics, or the caller would wait for ever.
        let _stopped = Stopped(self);
        let Some(mut output) = self.lock().output.take() else {
            return;
        };
        let mut error = None;
        while error.is_none() {
            let Some(item) = self.next() else {
                break;
            };
            error = work(&mut output, item).err();
            self.lock().busy = false;
            self.changed.notify_all();
        }
        let mut state = self.lock();
        state.output = Some(output);
        state.error = error;
    }

    /// The next item, once there is one, or `None` after the last.
    fn next(&self) -> Option<T> {
        let mut state = self.lock();
        loop {
            if let Some(item) = state.next.take() {
                state.busy = true;
                self.changed.notify_all();
                return Some(item);
            }
            if state.ended {
                return None;
            }
            state = self.wait(state);
        }
    }
}

impl<O, T, E> State<O, T, E> {
    fn has_room(&self, ahead: bool) -> bool {
        self.stopped || self.next.is_none() && (ahead || !self.busy)
    }
}

struct Stopped<'a, O, T, E>(&'a Shared<O, T, E>);

impl<O, T, E> Drop for Stopped<'_, O, T, E> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.stopped = true;
        state.next = None;
        self.0.changed.notify_all();
    }
}

impl<O, T, E> Writer<O, T, E> {
    /// Whether the caller waits for nothing when it gives an item.
    pub(super) fn has_room(&self) -> bool {
        self.thread.is_none() || self.shared.lock().has_room(self.ahead)
    }

    /// How many items the thread writes or keeps.
    pub(super) fn held(&self) -> usize {
        let state = self.shared.lock();
        usize::from(state.busy) + usize::from(state.next.is_some())
    }

    /// The output, unless the thread has it: before the first item and after
    /// [`Self::settle`].
    pub(super) fn output(&mut self) -> Option<&mut O> {
        self.output.as_mut()
    }

    /// How long the caller could not go on because the reader of the output
    /// took its time.
    pub(super) fn waited(&self) -> Duration {
        self.waited
    }

    /// The error of an item given before, if there was one.
    pub(super) fn check(&mut self) -> Result<(), E> {
        if self.thread.is_some() && self.shared.lock().stopped {
            return self.settle();
        }
        Ok(())
    }

    /// Waits until every item is written and takes the output back. Later
    /// items are written on the caller's thread.
    pub(super) fn settle(&mut self) -> Result<(), E> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        self.shared.lock().ended = true;
        self.shared.changed.notify_all();
        let before = self.clock.spent();
        let joined = thread.join();
        self.count_from(before);
        if let Err(panic) = joined {
            std::panic::resume_unwind(panic);
        }
        let mut state = self.shared.lock();
        self.output = state.output.take();
        state.error.take().map_or(Ok(()), Err)
    }

    fn count_from(&mut self, before: Duration) {
        let waited = self.clock.spent().saturating_sub(before);
        self.waited = self.waited.saturating_add(waited);
    }
}

impl<O: Send + 'static, T: Send + 'static, E: Send + 'static> Writer<O, T, E> {
    /// Writes with `work`, on a thread if `apart` and one can start. With
    /// `ahead` it keeps an item that waits while another is written. `clock` is
    /// the one `work` uses.
    pub(super) fn new(
        output: O,
        work: fn(&mut O, T) -> Result<(), E>,
        apart: bool,
        ahead: bool,
        clock: Arc<Clock>,
    ) -> Self {
        let state = State {
            output: None,
            next: None,
            busy: false,
            ended: false,
            stopped: false,
            error: None,
        };
        Self {
            work,
            apart,
            ahead,
            output: Some(output),
            thread: None,
            shared: Arc::new(Shared {
                state: Mutex::new(state),
                changed: Condvar::new(),
            }),
            clock,
            waited: Duration::ZERO,
        }
    }

    /// Writes `item`, or leaves it to the thread once there is room. The error
    /// may be that of an earlier item.
    pub(super) fn give(&mut self, item: T) -> Result<(), E> {
        if self.apart {
            self.start();
        }
        let before = self.clock.spent();
        if let Some(output) = &mut self.output {
            let result = (self.work)(output, item);
            self.count_from(before);
            return result;
        }
        let shared = Arc::clone(&self.shared);
        let mut state = shared.lock();
        if !state.has_room(self.ahead) {
            while !state.has_room(self.ahead) {
                state = shared.wait(state);
            }
            self.count_from(before);
        }
        if state.stopped {
            drop(state);
            return self.settle();
        }
        state.next = Some(item);
        shared.changed.notify_all();
        Ok(())
    }

    /// Starts the thread, which takes the output, or leaves all as it is.
    fn start(&mut self) {
        self.apart = false;
        self.shared.lock().output = self.output.take();
        let (work, shared) = (self.work, Arc::clone(&self.shared));
        let started = std::thread::Builder::new()
            .name("coreav-output".into())
            .spawn(move || shared.run(work));
        match started {
            Ok(thread) => self.thread = Some(thread),
            Err(_) => self.output = self.shared.lock().output.take(),
        }
    }
}

impl<O, T, E> Drop for Writer<O, T, E> {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let mut state = self.shared.lock();
            state.next = None;
            state.ended = true;
            drop(state);
            self.shared.changed.notify_all();
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
    use std::thread::{self, ThreadId};

    /// Writes a number once the test lets it, and fails at 13.
    struct Slow {
        written: Vec<(u32, ThreadId)>,
        begun: SyncSender<u32>,
        go: Receiver<()>,
        clock: Arc<Clock>,
    }

    fn write(slow: &mut Slow, n: u32) -> Result<(), u32> {
        let clock = Arc::clone(&slow.clock);
        clock.during(|| {
            let _ = slow.begun.send(n);
            let _ = slow.go.recv();
        });
        if n == 13 {
            return Err(n);
        }
        slow.written.push((n, thread::current().id()));
        Ok(())
    }

    type Numbers = Writer<Slow, u32, u32>;

    fn slow(apart: bool) -> (Numbers, Receiver<u32>, SyncSender<()>) {
        let (begun, began) = sync_channel(100);
        let (go, gone) = sync_channel(100);
        let clock = Arc::new(Clock::default());
        let output = Slow {
            written: Vec::new(),
            begun,
            go: gone,
            clock: Arc::clone(&clock),
        };
        (Writer::new(output, write, apart, true, clock), began, go)
    }

    fn numbers(writer: &mut Numbers) -> Vec<u32> {
        let written = &writer.output().unwrap().written;
        written.iter().map(|(n, _)| *n).collect()
    }

    #[test]
    fn items_are_written_in_order_and_settling_gives_the_output_back() {
        for apart in [false, true] {
            let (mut writer, _began, go) = slow(apart);
            (0..20).for_each(|_| go.send(()).unwrap());
            for n in 0..10 {
                assert_eq!(writer.give(n), Ok(()));
            }
            assert_eq!(writer.output().is_none(), apart);
            assert_eq!(writer.settle(), Ok(()));
            assert_eq!(writer.give(10), Ok(()));
            assert!(numbers(&mut writer).into_iter().eq(0..=10));
            let here = thread::current().id();
            let written = &writer.output().unwrap().written;
            assert!(written[..10].iter().all(|(_, id)| (*id != here) == apart));
            assert_eq!(written[10].1, here);
        }
    }

    #[test]
    fn one_item_waits_while_another_is_written() {
        let (mut writer, began, go) = slow(true);
        assert_eq!(writer.give(1), Ok(()));
        assert_eq!(began.recv(), Ok(1));
        assert!(writer.has_room());
        assert_eq!(writer.give(2), Ok(()));
        assert!(!writer.has_room());
        assert_eq!(writer.held(), 2);
        assert!(writer.waited().is_zero());
        let held = Duration::from_millis(100);
        // The caller had other work while the first part of the write ran.
        thread::sleep(held);
        let reader = thread::spawn(move || {
            thread::sleep(held);
            (0..3).for_each(|_| go.send(()).unwrap());
        });
        let gave = Instant::now();
        assert_eq!(writer.give(3), Ok(()));
        let (waited, gave) = (writer.waited(), gave.elapsed());
        assert!(waited > held / 2 && waited <= gave, "{waited:?} {gave:?}");
        assert_eq!(writer.settle(), Ok(()));
        reader.join().unwrap();
        assert_eq!(writer.held(), 0);
        assert_eq!(numbers(&mut writer), [1, 2, 3]);
    }

    #[test]
    fn without_an_item_ahead_the_caller_waits_for_the_one_written() {
        let (mut writer, began, go) = slow(true);
        writer.ahead = false;
        assert!(writer.has_room());
        assert_eq!(writer.give(1), Ok(()));
        assert_eq!(began.recv(), Ok(1));
        assert!(!writer.has_room());
        go.send(()).unwrap();
        assert_eq!(writer.give(2), Ok(()));
        assert_eq!(began.recv(), Ok(2));
        go.send(()).unwrap();
        assert_eq!(writer.settle(), Ok(()));
        assert_eq!(numbers(&mut writer), [1, 2]);
    }

    #[test]
    fn the_first_error_ends_the_writing() {
        for apart in [false, true] {
            let (mut writer, _began, go) = slow(apart);
            (0..20).for_each(|_| go.send(()).unwrap());
            assert_eq!(writer.give(1), Ok(()));
            let given = writer.give(13).and_then(|()| {
                assert!(apart);
                while !writer.shared.lock().stopped {
                    thread::yield_now();
                }
                assert!(writer.has_room());
                writer.give(2)
            });
            assert_eq!(given, Err(13));
            assert_eq!(writer.check(), Ok(()), "it is reported once");
            assert_eq!(numbers(&mut writer), [1]);
        }
        for look in [Writer::check, Writer::settle] {
            let (mut writer, _began, go) = slow(true);
            (0..2).for_each(|_| go.send(()).unwrap());
            assert_eq!(writer.give(13), Ok(()));
            while !writer.shared.lock().stopped {
                thread::yield_now();
            }
            assert_eq!(look(&mut writer), Err(13));
            assert!(numbers(&mut writer).is_empty());
        }
    }

    #[test]
    fn a_dropped_writer_ends_its_thread() {
        let (mut writer, began, go) = slow(true);
        assert_eq!(writer.give(1), Ok(()));
        assert_eq!(began.recv(), Ok(1));
        assert_eq!(writer.give(2), Ok(()));
        go.send(()).unwrap();
        drop(go);
        drop(writer);
        let rest: Vec<_> = began.iter().collect();
        assert!(rest.is_empty() || rest == [2]);
    }

    #[test]
    #[should_panic(expected = "the output broke")]
    fn a_panic_in_the_thread_is_the_callers() {
        let clock = Arc::new(Clock::default());
        let broken = |_: &mut (), _: u32| -> Result<(), u32> { panic!("the output broke") };
        let mut writer = Writer::new((), broken, true, true, clock);
        for _ in 0..3 {
            let _ = writer.give(1);
        }
        let _ = writer.settle();
    }
}
