//! Decoding several frames at once, each on a thread of its own: a frame
//! parses once the frames it parses from have parsed, then reconstructs and
//! filters its superblock rows as the rows it predicts from become final.
//!
//! Frames start in decoding order, on threads that take them in that order,
//! and a frame waits only for frames before it. So the first frame not yet
//! finished waits for none, and every wait ends.

use std::collections::VecDeque;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use crate::error::{Error, Result};
use crate::filter::{RowFilter, add_film_grain};
use crate::frame::FrameHeader;
use crate::parser::{Frame, Sources, frame_bytes};
use crate::recon::Scratch;
use crate::sequence::SequenceHeader;
use crate::stored::{Run, Stored};
use crate::tile::ParsedFrame;

const PANICKED: Error = Error::Invalid("the decoding of a frame panicked");
const STOPPED: Error = Error::Invalid("the decoder stopped before the frame was decoded");

/// Which frames are finished, by their number in decoding order.
#[derive(Debug, Default)]
pub(crate) struct Order {
    finished: Mutex<Finished>,
    changed: Condvar,
    /// The decoder is gone: frames stop at their next superblock row.
    stopped: AtomicBool,
}

#[derive(Debug, Default)]
struct Finished {
    /// The frames before this one are finished.
    first: u64,
    /// Whether each frame from `first` on is, up to the last one that is.
    later: VecDeque<bool>,
    /// The first frame that failed, of those finished.
    failed: Option<(u64, Error)>,
}

impl Order {
    fn lock(&self) -> MutexGuard<'_, Finished> {
        self.finished.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn finish(&self, number: u64, result: Result<()>) {
        let mut f = self.lock();
        if let Err(error) = result
            && f.failed.is_none_or(|(first, _)| number < first)
        {
            f.failed = Some((number, error));
        }
        let i = number.saturating_sub(f.first) as usize;
        if f.later.len() <= i {
            f.later.resize(i + 1, false);
        }
        if let Some(finished) = f.later.get_mut(i) {
            *finished = true;
        }
        while f.later.front() == Some(&true) {
            f.later.pop_front();
            f.first += 1;
        }
        drop(f);
        self.changed.notify_all();
    }

    /// Waits until the frames before `end` are finished, and returns the
    /// error of the first of them that failed.
    pub(crate) fn wait(&self, end: u64) -> Result<()> {
        let mut f = self.lock();
        while f.first < end {
            f = self.changed.wait(f).unwrap_or_else(PoisonError::into_inner);
        }
        match f.failed {
            Some((number, error)) if number < end => Err(error),
            _ => Ok(()),
        }
    }

    /// Whether the frames before `end` are finished.
    pub(crate) fn is_finished(&self, end: u64) -> bool {
        self.lock().first >= end
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }
}

/// The film grain copy (7.18.3) of a frame, which `output` receives.
pub(crate) struct Grain {
    pub(crate) sequence: SequenceHeader,
    pub(crate) header: FrameHeader,
    pub(crate) source: Arc<Stored>,
    pub(crate) output: Arc<Stored>,
}

impl Grain {
    pub(crate) fn run(&self) -> Result<()> {
        let mut samples = self.source.samples()?.try_clone()?;
        add_film_grain(&self.sequence, &self.header, &mut samples)?;
        self.output.finish(Arc::new(samples));
        #[cfg(test)]
        if self.header.show_existing_frame || !self.header.frame_type.is_intra() {
            crate::tile::tests::coverage::grain_output();
        }
        Ok(())
    }
}

/// A frame to decode, with everything its decoding reads.
pub(crate) struct FrameTask {
    pub(crate) sequence: SequenceHeader,
    pub(crate) header: FrameHeader,
    pub(crate) sources: Sources,
    pub(crate) tiles: QueuedTiles,
    pub(crate) output: Arc<Stored>,
}

/// The tiles of a frame read so far.
#[derive(Default)]
pub(crate) struct QueuedTiles {
    data: Vec<u8>,
    /// Where each tile's bytes are in `data`, from tile 0 on.
    tiles: Vec<Range<usize>>,
}

impl QueuedTiles {
    pub(crate) fn push(&mut self, tile: &[u8]) -> Result<()> {
        let too_large = Error::Limit(crate::error::LimitKind::Memory);
        self.data.try_reserve(tile.len()).map_err(|_| too_large)?;
        let start = self.data.len();
        self.data.extend_from_slice(tile);
        self.tiles.push(start..self.data.len());
        Ok(())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.tiles.is_empty()
    }

    fn iter(&self) -> impl Iterator<Item = (u32, &[u8])> {
        (0u32..).zip(&self.tiles).map(|(i, range)| {
            let data = self.data.get(range.clone()).unwrap_or_default();
            (i, data)
        })
    }
}

/// What a thread keeps from one frame to the next.
#[derive(Default)]
struct Worker {
    parsed: ParsedFrame,
    scratch: Scratch,
}

impl FrameTask {
    /// Whether every tile was read: a frame whose later tile groups are lost
    /// is decoded only for the errors of the others.
    fn is_whole(&self) -> bool {
        self.tiles.tiles.len() == self.header.tile_info.num_tiles() as usize
    }

    /// Decodes the frame superblock by superblock, as one thread does, once
    /// the frames it reads are finished.
    fn run_in_order(&self) -> Result<()> {
        let (seq, hdr) = (&self.sequence, &self.header);
        let mut frame = Frame::new(hdr, seq, &self.sources)?;
        for (tile_num, data) in self.tiles.iter() {
            frame.decode_tile(hdr, seq, tile_num, data)?;
        }
        if self.is_whole() {
            let (saved, samples) = frame.finish(hdr, seq)?;
            self.output.save(saved);
            self.output.finish(Arc::new(samples));
        }
        Ok(())
    }

    fn run(&self, worker: &mut Worker, order: &Order) -> Result<()> {
        if !self.is_whole() {
            return self.run_in_order();
        }
        self.by_rows(worker, order)
    }

    /// Parses the frame, then reconstructs and filters it row by row. The
    /// errors that streams give are those of symbols, so that parsing every
    /// tile first meets the first of them that [`FrameTask::run_in_order`]
    /// does.
    fn by_rows(&self, worker: &mut Worker, order: &Order) -> Result<()> {
        let (seq, hdr) = (&self.sequence, &self.header);
        let Worker { parsed, scratch } = worker;
        let mut frame = Frame::new(hdr, seq, &self.sources)?;
        parsed.start(seq, hdr)?;
        for (tile_num, data) in self.tiles.iter() {
            if order.stopped() {
                return Err(STOPPED);
            }
            frame.parse_tile(hdr, seq, tile_num, data, parsed)?;
        }
        self.output.save(frame.saved(hdr, seq)?);
        parsed.order_by_rows();
        let Frame {
            blocks,
            mut samples,
            refs,
            ..
        } = frame;
        scratch.start_frame(&refs);
        let mut filter = RowFilter::new(seq, hdr, &blocks, &samples)?;
        let mut published = 0;
        let mi_rows = hdr.size.mi_rows as usize;
        parsed.reconstruct(
            (seq, hdr),
            &blocks,
            &refs,
            &mut samples,
            scratch,
            |samples, end| {
                if order.stopped() {
                    return Err(STOPPED);
                }
                let last = filter.advance(samples, end)?;
                if self.output.is_referenced() && end < mi_rows {
                    let rows = core::mem::replace(&mut published, last)..last;
                    self.output.publish(Run {
                        samples: filter.copy_rows(samples, rows.clone())?,
                        rows,
                    })?;
                }
                Ok(())
            },
        )?;
        self.output.finish(Arc::new(filter.finish(samples)?));
        Ok(())
    }
}

enum Work {
    Frame(Box<FrameTask>, Option<Box<Grain>>),
    Grain(Box<Grain>),
    #[cfg(test)]
    Panic,
}

impl Work {
    fn run(&self, worker: &mut Worker, order: &Order) -> Result<()> {
        match self {
            Work::Frame(task, grain) => {
                task.run(worker, order)?;
                grain.as_ref().map_or(Ok(()), |g| g.run())
            }
            Work::Grain(grain) => grain.run(),
            #[cfg(test)]
            Work::Panic => panic!("a frame that panics"),
        }
    }

    /// Ends the wait of every frame and picture that reads what `self`, which
    /// failed, was to give.
    fn fail(&self) {
        let grain = match self {
            Work::Frame(task, grain) => {
                task.output.fail();
                grain.as_ref()
            }
            Work::Grain(grain) => Some(grain),
            #[cfg(test)]
            Work::Panic => None,
        };
        if let Some(grain) = grain {
            grain.output.fail();
        }
    }
}

/// The threads of a decoder.
pub(crate) struct Threads {
    order: Arc<Order>,
    work: Option<Sender<(u64, Work)>>,
    threads: Vec<JoinHandle<()>>,
    /// The number of the next frame, and the bytes of the last ones, one for
    /// each thread.
    next: u64,
    recent: VecDeque<u64>,
    /// How many frames the last one may be in flight with, itself included.
    depth: usize,
}

impl Threads {
    /// `count` threads, or fewer when the system starts no more; `None` when
    /// that leaves one or none.
    pub(crate) fn start(count: usize) -> Option<Threads> {
        let (sender, receiver) = channel();
        let receiver = Arc::new(Mutex::new(receiver));
        let order = Arc::new(Order::default());
        let threads: Vec<_> = (0..count)
            .map_while(|_| {
                let (receiver, order) = (Arc::clone(&receiver), Arc::clone(&order));
                std::thread::Builder::new()
                    .name("coreav-av1".into())
                    .spawn(move || work(&receiver, &order))
                    .ok()
            })
            .collect();
        let started = Threads {
            order,
            work: Some(sender),
            depth: threads.len(),
            threads,
            next: 0,
            recent: VecDeque::new(),
        };
        (started.threads.len() > 1).then_some(started)
    }

    pub(crate) fn order(&self) -> &Arc<Order> {
        &self.order
    }

    /// How many frames have been given to the threads.
    pub(crate) fn given(&self) -> u64 {
        self.next
    }

    pub(crate) fn depth(&self) -> usize {
        self.depth
    }

    /// The bytes a frame needs while it is in flight, beside those of the
    /// reference slots: what one thread needs, its parsed blocks, its tiles
    /// and the copies of its final rows.
    fn bytes(task: &FrameTask) -> u64 {
        let (seq, hdr) = (&task.sequence, &task.header);
        frame_bytes(seq, hdr)
            .saturating_add(ParsedFrame::bytes_for(seq, hdr))
            .saturating_add(task.output.bytes())
            .saturating_add(task.tiles.data.capacity() as u64)
    }

    /// Decodes `task` with as many frames before it as fit `spare` bytes, or
    /// on the calling thread once they are all finished when none does.
    /// Its result goes to [`Threads::order`].
    pub(crate) fn frame(&mut self, task: FrameTask, grain: Option<Grain>, spare: u64) {
        if self.recent.len() >= self.threads.len() {
            self.recent.pop_front();
        }
        self.recent.push_back(Threads::bytes(&task));
        let largest = self.recent.iter().copied().max().unwrap_or(0).max(1);
        let fit = usize::try_from(spare / largest).unwrap_or(usize::MAX);
        self.depth = fit.clamp(1, self.threads.len());
        self.give(Work::Frame(Box::new(task), grain.map(Box::new)));
    }

    pub(crate) fn grain(&mut self, grain: Grain) {
        self.give(Work::Grain(Box::new(grain)));
    }

    fn give(&mut self, work: Work) {
        let number = self.next;
        self.next += 1;
        // The result is the order's to report.
        let _ = self
            .order
            .wait((number + 1).saturating_sub(self.depth as u64));
        if self.depth == 1 {
            let done = match &work {
                Work::Frame(task, grain) => task
                    .run_in_order()
                    .and_then(|()| grain.as_ref().map_or(Ok(()), |g| g.run())),
                Work::Grain(grain) => grain.run(),
                #[cfg(test)]
                Work::Panic => Err(PANICKED),
            };
            if done.is_err() {
                work.fail();
            }
            self.order.finish(number, done);
            return;
        }
        let sent = match &self.work {
            Some(sender) => sender.send((number, work)).map_err(|e| e.0.1),
            None => Err(work),
        };
        if let Err(work) = sent {
            work.fail();
            self.order.finish(number, Err(STOPPED));
        }
    }

    /// Waits until every frame is finished, and returns the first error.
    pub(crate) fn wait(&self) -> Result<()> {
        self.order.wait(self.next)
    }
}

impl Drop for Threads {
    fn drop(&mut self) {
        self.order.stopped.store(true, Ordering::Relaxed);
        self.work = None;
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// Decodes the frames `receiver` gives until the decoder is gone.
fn work(receiver: &Mutex<Receiver<(u64, Work)>>, order: &Order) {
    let mut worker = Worker::default();
    loop {
        let next = receiver
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recv();
        let Ok((number, work)) = next else {
            return;
        };
        let done = if order.stopped() {
            Err(STOPPED)
        } else {
            catch_unwind(AssertUnwindSafe(|| work.run(&mut worker, order))).unwrap_or_else(|_| {
                worker = Worker::default();
                Err(PANICKED)
            })
        };
        if done.is_err() {
            work.fail();
        }
        worker.scratch.end_frame();
        drop(work);
        order.finish(number, done);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_that_panics_fails_and_leaves_the_threads_running() {
        let mut threads = Threads::start(2).unwrap();
        threads.give(Work::Panic);
        assert_eq!(threads.wait(), Err(PANICKED));
        for _ in 0..4 {
            threads.give(Work::Panic);
        }
        assert_eq!(threads.wait(), Err(PANICKED));
        assert!(threads.order.is_finished(5));
    }

    #[test]
    fn the_first_error_in_decoding_order_is_reported_whichever_comes_first() {
        let order = Order::default();
        order.finish(2, Err(STOPPED));
        assert!(!order.is_finished(1));
        order.finish(0, Ok(()));
        assert_eq!(order.wait(1), Ok(()));
        order.finish(1, Err(PANICKED));
        assert_eq!(order.wait(1), Ok(()));
        assert_eq!(order.wait(2), Err(PANICKED));
        assert_eq!(order.wait(3), Err(PANICKED));
    }
}
