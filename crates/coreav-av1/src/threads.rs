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

use crate::error::{Error, LimitKind, Result};
use crate::filter::{RowFilter, add_film_grain, grain_bytes};
use crate::frame::FrameHeader;
use crate::parser::{Frame, OWN_BYTES, Sources, frame_bytes};
use crate::recon::{Samples, Scratch};
use crate::sequence::SequenceHeader;
use crate::stored::{Buffers, EVERY_ROW, Final, Stored};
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

    /// How many of the frames before `end` may not be finished.
    fn unfinished(&self, end: u64) -> u64 {
        end.saturating_sub(self.lock().first)
    }

    /// Whether a finished frame failed.
    pub(crate) fn has_failed(&self) -> bool {
        self.lock().failed.is_some()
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
    /// The most bytes that making the copy takes, the copy included.
    pub(crate) fn bytes(&self) -> u64 {
        OWN_BYTES.saturating_add(grain_bytes(&self.sequence, &self.header))
    }

    pub(crate) fn run(&self) -> Result<()> {
        let mut samples = self.source.samples()?.try_copy()?;
        add_film_grain(&self.sequence, &self.header, &mut samples)?;
        self.output.finish(Final::frame(samples.finish(), None));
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
    pub(crate) fn len(&self) -> usize {
        self.data.len()
    }

    /// Makes room for `tiles` tiles of `bytes` in all.
    pub(crate) fn reserve(&mut self, tiles: usize, bytes: usize) -> Result<()> {
        let too_large = |_| Error::Limit(LimitKind::Memory);
        self.tiles.try_reserve_exact(tiles).map_err(too_large)?;
        self.data.try_reserve_exact(bytes).map_err(too_large)
    }

    pub(crate) fn push(&mut self, tile: &[u8]) {
        let start = self.data.len();
        self.data.extend_from_slice(tile);
        self.tiles.push(start..self.data.len());
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.tiles.is_empty()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (u32, &[u8])> {
        (0u32..).zip(&self.tiles).map(|(i, range)| {
            let data = self.data.get(range.clone()).unwrap_or_default();
            (i, data)
        })
    }
}

/// What the decoding of a frame leaves for that of a later one to fill: its
/// records, and the buffers of its reconstruction.
struct Workspace {
    parsed: ParsedFrame,
    scratch: Scratch,
}

impl Workspace {
    fn new(seq: &SequenceHeader, hdr: &FrameHeader) -> Workspace {
        Workspace {
            parsed: ParsedFrame::default(),
            scratch: Scratch::new(seq, hdr),
        }
    }

    /// The bytes it takes for a frame of `hdr`.
    fn bytes_for(seq: &SequenceHeader, hdr: &FrameHeader) -> u64 {
        ParsedFrame::bytes_for(seq, hdr) + Scratch::bytes_for(seq, hdr)
    }

    /// Whether a frame of `hdr` can fill it as it is.
    fn is_for(&self, seq: &SequenceHeader, hdr: &FrameHeader) -> bool {
        self.parsed.is_for(seq, hdr) && self.scratch.is_for(seq, hdr)
    }
}

/// The workspaces no frame is using.
type Workspaces = Mutex<Vec<Workspace>>;

fn lock(idle: &Workspaces) -> MutexGuard<'_, Vec<Workspace>> {
    idle.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the threads take from one frame to the next. A thread that decodes
/// none holds nothing.
#[derive(Clone, Default)]
struct Idle {
    workspaces: Arc<Workspaces>,
    buffers: Arc<Buffers>,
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
        let mut frame = Frame::new(hdr, seq, &self.sources, None)?;
        for (tile_num, data) in self.tiles.iter() {
            frame.decode_tile(hdr, seq, tile_num, data)?;
        }
        if self.is_whole() {
            frame.finish(hdr, seq, &self.output)?;
        }
        Ok(())
    }

    fn run(&self, idle: &Idle, order: &Order) -> Result<()> {
        if !self.is_whole() {
            return self.run_in_order();
        }
        self.by_rows(idle, order)
    }

    /// Parses the frame, then reconstructs and filters it row by row. The
    /// errors that streams give are those of symbols, so that parsing every
    /// tile first meets the first of them that [`FrameTask::run_in_order`]
    /// does.
    fn by_rows(&self, idle: &Idle, order: &Order) -> Result<()> {
        let (seq, hdr) = (&self.sequence, &self.header);
        let mut frame = Frame::new(hdr, seq, &self.sources, idle.buffers.take_frame())?;
        let workspace = lock(&idle.workspaces).pop();
        let mut workspace = workspace
            .filter(|w| w.is_for(seq, hdr))
            .unwrap_or_else(|| Workspace::new(seq, hdr));
        let Workspace { parsed, scratch } = &mut workspace;
        parsed.start(seq, hdr)?;
        for (tile_num, data) in self.tiles.iter() {
            if order.stopped() {
                return Err(STOPPED);
            }
            frame.parse_tile(hdr, seq, tile_num, data, parsed)?;
        }
        if self.output.is_referenced() {
            self.output.save(frame.saved(hdr, seq)?);
        }
        parsed.order_by_rows();
        let Frame {
            blocks,
            mut samples,
            refs,
            ..
        } = frame;
        scratch.start_frame(&refs);
        let mut filter = RowFilter::new(seq, hdr, &blocks, &samples)?;
        self.output
            .start(Final::frame(filter.shared(&samples), Some(&idle.buffers)));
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
                    filter.finish_rows(samples, last)?;
                    self.output.publish(last);
                }
                Ok(())
            },
        )?;
        filter.finish(samples)?.finish();
        self.output.publish(EVERY_ROW);
        scratch.end_frame();
        lock(&idle.workspaces).push(workspace);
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
    fn run(&self, idle: &Idle, order: &Order) -> Result<()> {
        match self {
            Work::Frame(task, grain) => {
                task.run(idle, order)?;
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
    idle: Idle,
    /// The number of the next frame, the bytes the last one admitted needs
    /// and those the ones before it that may still be in flight do.
    next: u64,
    last: u64,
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
        let idle = Idle::default();
        let threads: Vec<_> = (0..count)
            .map_while(|_| {
                let (receiver, order) = (Arc::clone(&receiver), Arc::clone(&order));
                let idle = idle.clone();
                std::thread::Builder::new()
                    .name("coreav-av1".into())
                    .spawn(move || work(&receiver, &order, &idle))
                    .ok()
            })
            .collect();
        let started = Threads {
            order,
            work: Some(sender),
            depth: threads.len(),
            threads,
            idle,
            next: 0,
            last: 0,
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

    /// Keeps `count` more records of frames of `hdr`.
    #[cfg(test)]
    pub(crate) fn keep_records(&self, seq: &SequenceHeader, hdr: &FrameHeader, count: usize) {
        for _ in 0..count {
            let mut workspace = Workspace::new(seq, hdr);
            let started = workspace.parsed.start(seq, hdr);
            started.unwrap_or_else(|e| panic!("{e}"));
            lock(&self.idle.workspaces).push(workspace);
        }
    }

    #[cfg(test)]
    pub(crate) fn in_flight(&self) -> u64 {
        self.order.unfinished(self.next)
    }

    #[cfg(test)]
    pub(crate) fn buffers(&self) -> &Buffers {
        &self.idle.buffers
    }

    #[cfg(test)]
    pub(crate) fn shared_buffers(&self) -> Arc<Buffers> {
        Arc::clone(&self.idle.buffers)
    }

    #[cfg(test)]
    pub(crate) fn records_kept(&self) -> usize {
        lock(&self.idle.workspaces).len()
    }

    pub(crate) fn depth(&self) -> usize {
        self.depth
    }

    /// The bytes a frame with `tiles` bytes of tiles needs while it is in
    /// flight, beside what it leaves: its arrays, the row the filters keep
    /// back, its workspace and its tiles. The samples it leaves
    /// are those it decodes, or with superres those it upscales them to.
    pub(crate) fn bytes(seq: &SequenceHeader, hdr: &FrameHeader, tiles: usize) -> u64 {
        let ranges = u64::from(hdr.tile_info.num_tiles()) * size_of::<Range<usize>>() as u64;
        [
            Samples::row_bytes(seq, hdr),
            Workspace::bytes_for(seq, hdr),
            tiles as u64,
            ranges,
        ]
        .iter()
        .fold(frame_bytes(seq, hdr), |sum, &n| sum.saturating_add(n))
        .saturating_sub(Samples::bytes_for(seq, hdr))
    }

    /// Whether the next frame can be in flight, with `tiles` bytes of tiles
    /// and `room` bytes for all the frames in flight. Sets how many may be,
    /// and waits until no more than the others are. When it cannot, every
    /// frame is finished and the threads hold nothing.
    pub(crate) fn admit(
        &mut self,
        seq: &SequenceHeader,
        hdr: &FrameHeader,
        tiles: usize,
        room: u64,
    ) -> Result<bool> {
        self.make_room(Threads::bytes(seq, hdr, tiles), room)?;
        lock(&self.idle.workspaces).retain(|r| r.is_for(seq, hdr));
        Ok(self.depth > 1)
    }

    fn make_room(&mut self, need: u64, room: u64) -> Result<()> {
        self.last = need;
        let most = self.recent.iter().fold(need, |most, &n| most.max(n));
        let fit = usize::try_from(room / most.max(1)).unwrap_or(usize::MAX);
        self.depth = fit.clamp(1, self.threads.len());
        self.order
            .wait((self.next + 1).saturating_sub(self.depth as u64))?;
        let workspaces = if self.depth == 1 {
            0
        } else {
            self.depth
                .saturating_sub(self.order.unfinished(self.next) as usize)
        };
        lock(&self.idle.workspaces).truncate(workspaces);
        self.idle.buffers.set_limit(self.kept_at_most(most, room));
        Ok(())
    }

    /// The most bytes that samples nothing reads may have with `room` bytes
    /// for all the frames in flight, none of which needs more than `most`.
    fn kept_at_most(&self, most: u64, room: u64) -> u64 {
        if self.depth == 1 {
            return 0;
        }
        room.saturating_sub((self.depth as u64).saturating_mul(most))
    }

    /// Decodes `task`, which [`Threads::admit`] admitted. Its result goes to
    /// [`Threads::order`].
    pub(crate) fn frame(&mut self, task: FrameTask, grain: Option<Grain>) {
        self.give(Work::Frame(Box::new(task), grain.map(Box::new)));
    }

    /// Makes the copy `grain` describes, with `room` bytes for all the frames
    /// in flight.
    pub(crate) fn grain(&mut self, grain: Grain, room: u64) -> Result<()> {
        self.make_room(grain.bytes(), room)?;
        self.give(Work::Grain(Box::new(grain)));
        Ok(())
    }

    fn give(&mut self, work: Work) {
        if self.recent.len() + 1 >= self.threads.len() {
            self.recent.pop_front();
        }
        self.recent.push_back(self.last);
        let number = self.next;
        self.next += 1;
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
        self.idle.buffers.set_limit(0);
    }
}

/// Decodes the frames `receiver` gives until the decoder is gone.
fn work(receiver: &Mutex<Receiver<(u64, Work)>>, order: &Order, idle: &Idle) {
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
            catch_unwind(AssertUnwindSafe(|| work.run(idle, order))).unwrap_or(Err(PANICKED))
        };
        if done.is_err() {
            work.fail();
        }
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
    fn the_largest_frame_in_flight_decides_how_many_may_be() {
        let mut threads = Threads::start(4).unwrap();
        threads.make_room(50, 100).unwrap();
        assert_eq!(threads.depth(), 2);
        for small_after in 1..5 {
            threads.give(Work::Panic);
            let _ = threads.make_room(1, 100);
            let depth = if small_after < 4 { 2 } else { 4 };
            assert_eq!(threads.depth(), depth, "{small_after}");
        }
    }

    #[test]
    fn samples_are_kept_in_what_the_frames_that_may_be_in_flight_leave() {
        let mut threads = Threads::start(4).unwrap();
        // The bytes the next frame needs, the room, how many frames may be in
        // flight, and the limit.
        for (need, room, depth, limit) in [
            (20, 100, 4, 20),
            (20, 79, 3, 19),
            (50, 149, 2, 49),
            (50, 100, 2, 0),
            (50, 99, 1, 0),
            (0, 90, 4, 90),
        ] {
            threads.make_room(need, room).unwrap();
            assert_eq!((threads.depth(), threads.buffers().limit()), (depth, limit));
        }
        // A frame before it that needs more.
        threads.recent = [50].into();
        threads.make_room(20, 120).unwrap();
        assert_eq!((threads.depth(), threads.buffers().limit()), (2, 20));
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
