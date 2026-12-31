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

/// What the thread runs.
type Run = Box<dyn FnOnce() + Send>;

struct Shared<O, T, E> {
    state: Mutex<State<O, T, E>>,
    changed: Condvar,
}

/// What the thread writes or keeps.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Held {
    pub(super) items: usize,
    pub(super) bytes: u64,
}

struct State<O, T, E> {
    /// Here for the thread when it starts, and for the caller when it ends.
    output: Option<O>,
    /// With its bytes.
    next: Option<(T, u64)>,
    /// The bytes of the item that the thread writes.
    busy: Option<u64>,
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

    /// The state once it is `ready` or the thread has stopped, and whether
    /// that took a wait.
    fn once(
        &self,
        ready: impl Fn(&State<O, T, E>) -> bool,
    ) -> (MutexGuard<'_, State<O, T, E>>, bool) {
        let (mut state, mut waited) = (self.lock(), false);
        while !state.stopped && !ready(&state) {
            state = self.wait(state);
            waited = true;
        }
        (state, waited)
    }

    fn run(&self, work: fn(&mut O, T) -> Result<(), E>) {
        // Also when `work` panics, or the caller would wait for ever.
        let _stopped = Stopped(self);
        let Some(mut output) = self.lock().output.take() else {
            return;
        };
        while let Some(item) = self.next() {
            let written = work(&mut output, item);
            let mut state = self.lock();
            state.busy = None;
            if let Err(error) = written {
                // In one step, or a caller could take the item for written.
                state.error = Some(error);
                state.output = Some(output);
                state.stop();
                return;
            }
            drop(state);
            self.changed.notify_all();
        }
        self.lock().output = Some(output);
    }

    /// The next item, once there is one, or `None` after the last.
    fn next(&self) -> Option<T> {
        let mut state = self.lock();
        loop {
            if let Some((item, bytes)) = state.next.take() {
                state.busy = Some(bytes);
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
        self.stopped || self.next.is_none() && (ahead || self.busy.is_none())
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.next = None;
    }

    fn held(&self) -> Held {
        let next = self.next.as_ref().map(|(_, bytes)| *bytes);
        let bytes = [self.busy, next];
        Held {
            items: bytes.iter().flatten().count(),
            bytes: (bytes.into_iter().flatten()).fold(0, u64::saturating_add),
        }
    }
}

struct Stopped<'a, O, T, E>(&'a Shared<O, T, E>);

impl<O, T, E> Drop for Stopped<'_, O, T, E> {
    fn drop(&mut self) {
        self.0.lock().stop();
        self.0.changed.notify_all();
    }
}

impl<O, T, E> Writer<O, T, E> {
    /// Whether the caller waits for nothing when it gives an item.
    pub(super) fn has_room(&self) -> bool {
        self.thread.is_none() || self.shared.lock().has_room(self.ahead)
    }

    /// What the thread writes or keeps.
    pub(super) fn held(&self) -> Held {
        self.shared.lock().held()
    }

    /// Waits until the thread has written an item, if it has any. The error is
    /// that of an item given before.
    pub(super) fn wait(&mut self) -> Result<(), E> {
        let before = self.clock.spent();
        let items = self.held().items;
        let written = |state: &State<_, _, _>| items == 0 || state.held().items < items;
        let waited = self.shared.once(written).1;
        if waited {
            self.count_from(before);
        }
        self.check()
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
            busy: None,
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

    /// Writes `item`, which takes `bytes`, or leaves it to the thread once there
    /// is room. The error may be that of an earlier item.
    pub(super) fn give(&mut self, item: T, bytes: u64) -> Result<(), E> {
        if self.apart {
            self.start(|run| (std::thread::Builder::new().name("coreav-output".into())).spawn(run));
        }
        let before = self.clock.spent();
        if let Some(output) = &mut self.output {
            let result = (self.work)(output, item);
            self.count_from(before);
            return result;
        }
        let shared = Arc::clone(&self.shared);
        let ahead = self.ahead;
        let (mut state, waited) = shared.once(|state| state.has_room(ahead));
        if waited {
            self.count_from(before);
        }
        if state.stopped {
            drop(state);
            return self.settle();
        }
        state.next = Some((item, bytes));
        shared.changed.notify_all();
        Ok(())
    }

    /// Starts the thread, which takes the output, or leaves all as it is when
    /// `spawn` can't start one.
    fn start(&mut self, spawn: fn(Run) -> std::io::Result<JoinHandle<()>>) {
        self.apart = false;
        self.shared.lock().output = self.output.take();
        let (work, shared) = (self.work, Arc::clone(&self.shared));
        match spawn(Box::new(move || shared.run(work))) {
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
                assert_eq!(writer.give(n, 10), Ok(()));
            }
            assert_eq!(writer.output().is_none(), apart);
            assert_eq!(writer.settle(), Ok(()));
            assert_eq!(writer.give(10, 10), Ok(()));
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
        assert_eq!(writer.give(1, 10), Ok(()));
        assert_eq!(began.recv(), Ok(1));
        assert!(writer.has_room());
        assert_eq!(writer.give(2, 10), Ok(()));
        assert!(!writer.has_room());
        let held = |items, bytes| Held { items, bytes };
        assert_eq!(writer.held(), held(2, 20));
        assert!(writer.waited().is_zero());
        let held = Duration::from_millis(100);
        // The caller had other work while the first part of the write ran.
        thread::sleep(held);
        let reader = thread::spawn(move || {
            thread::sleep(held);
            (0..3).for_each(|_| go.send(()).unwrap());
        });
        let gave = Instant::now();
        assert_eq!(writer.give(3, 10), Ok(()));
        let (waited, gave) = (writer.waited(), gave.elapsed());
        assert!(waited > held / 2 && waited <= gave, "{waited:?} {gave:?}");
        assert_eq!(writer.settle(), Ok(()));
        reader.join().unwrap();
        assert_eq!(writer.held(), Held::default());
        assert_eq!(numbers(&mut writer), [1, 2, 3]);
    }

    #[test]
    fn without_an_item_ahead_the_caller_waits_for_the_one_written() {
        let (mut writer, began, go) = slow(true);
        writer.ahead = false;
        assert!(writer.has_room());
        assert_eq!(writer.give(1, 10), Ok(()));
        assert_eq!(began.recv(), Ok(1));
        assert!(!writer.has_room());
        go.send(()).unwrap();
        assert_eq!(writer.give(2, 10), Ok(()));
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
            assert_eq!(writer.give(1, 10), Ok(()));
            let given = writer.give(13, 10).and_then(|()| {
                assert!(apart);
                while !writer.shared.lock().stopped {
                    thread::yield_now();
                }
                assert!(writer.has_room());
                writer.give(2, 10)
            });
            assert_eq!(given, Err(13));
            assert_eq!(writer.check(), Ok(()), "it is reported once");
            assert_eq!(numbers(&mut writer), [1]);
        }
        for look in [Writer::check, Writer::settle] {
            let (mut writer, _began, go) = slow(true);
            (0..2).for_each(|_| go.send(()).unwrap());
            assert_eq!(writer.give(13, 10), Ok(()));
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
        assert_eq!(writer.give(1, 10), Ok(()));
        assert_eq!(began.recv(), Ok(1));
        assert_eq!(writer.give(2, 10), Ok(()));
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
            let _ = writer.give(1, 10);
        }
        let _ = writer.settle();
    }

    #[test]
    fn waiting_ends_with_the_next_written_item() {
        let (mut writer, began, go) = slow(true);
        assert_eq!(writer.wait(), Ok(()));
        for n in [1, 13] {
            assert_eq!(writer.give(n, 10), Ok(()));
        }
        assert_eq!(began.recv(), Ok(1));
        let wait = Duration::from_millis(100);
        let reader = thread::spawn(move || {
            for _ in 0..2 {
                thread::sleep(wait);
                go.send(()).unwrap();
            }
        });
        assert_eq!(writer.wait(), Ok(()));
        assert_eq!(writer.held().items, 1);
        assert!(writer.waited() > wait / 2);
        assert_eq!(writer.wait(), Err(13));
        assert_eq!(writer.held(), Held::default());
        assert_eq!(numbers(&mut writer), [1]);
        reader.join().unwrap();
    }

    /// The thread and the caller meet at the lock in another order each time.
    #[test]
    fn a_failed_item_is_never_seen_as_written() {
        let looks: [fn(&mut Numbers); 2] = [
            |_| {},
            |writer| {
                while writer.held().items > 0 {
                    std::hint::spin_loop();
                }
            },
        ];
        for look in looks {
            for _ in 0..3_000 {
                let (mut writer, _began, go) = slow(true);
                assert_eq!(writer.give(13, 10), Ok(()));
                go.send(()).unwrap();
                look(&mut writer);
                assert_eq!(writer.wait(), Err(13));
                assert!(numbers(&mut writer).is_empty());
            }
        }
    }

    #[test]
    fn settling_counts_the_time_of_a_write_that_still_runs() {
        let (mut writer, began, go) = slow(true);
        assert_eq!(writer.give(1, 10), Ok(()));
        assert_eq!(began.recv(), Ok(1));
        let wait = Duration::from_millis(100);
        let reader = thread::spawn(move || {
            thread::sleep(wait);
            go.send(()).unwrap();
        });
        assert_eq!(writer.settle(), Ok(()));
        assert!(writer.waited() > wait / 2);
        reader.join().unwrap();
    }

    #[test]
    fn without_a_thread_the_caller_writes() {
        let (mut writer, _began, go) = slow(true);
        (0..2).for_each(|_| go.send(()).unwrap());
        writer.start(|_| Err(std::io::ErrorKind::WouldBlock.into()));
        assert!(writer.output().is_some());
        for n in [1, 2] {
            assert_eq!(writer.give(n, 10), Ok(()));
        }
        assert_eq!(numbers(&mut writer), [1, 2]);
    }

    /// Whether a caller that does `rest` with a writer comes back when the
    /// thread panics while it writes the caller's first item.
    fn comes_back(rest: fn(&mut Writer<Receiver<()>, u32, u32>)) -> bool {
        let (go, gone) = sync_channel(1);
        let (done, ended) = sync_channel::<()>(1);
        let caller = thread::spawn(move || {
            let _done = done;
            let broken = |go: &mut Receiver<()>, _: u32| -> Result<(), u32> {
                let _ = go.recv();
                panic!("the output broke")
            };
            let mut writer = Writer::new(gone, broken, true, true, Arc::default());
            let _ = writer.give(0, 10);
            rest(&mut writer);
        });
        thread::sleep(Duration::from_millis(100));
        go.send(()).unwrap();
        let ended = ended.recv_timeout(Duration::from_secs(20));
        ended == Err(std::sync::mpsc::RecvTimeoutError::Disconnected) && caller.join().is_err()
    }

    #[test]
    fn a_panic_in_the_thread_ends_the_callers_wait() {
        assert!(comes_back(|writer| {
            let _ = writer.give(1, 10);
            let _ = writer.give(2, 10);
        }));
        assert!(comes_back(|writer| {
            let _ = writer.wait();
        }));
    }
}
