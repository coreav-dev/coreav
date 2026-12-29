//! A decoded frame as later frames read it, while a thread may still be
//! decoding it: first what parsing it left for frames to parse from, then
//! its samples, whose rows they read as they become final.

use std::ops::Deref;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::cdf::Cdfs;
use crate::error::{Error, Result};
use crate::frame::FrameHeader;
use crate::recon::{Samples, SharedFrame};
use crate::refs::SavedMv;
use crate::sequence::SequenceHeader;

/// The error of a frame that reads one whose decoding failed. That one comes
/// before it in decoding order, so its own error is the one reported.
const FAILED: Error = Error::Invalid("a reference frame failed to decode");

/// What the reference frame update process (7.20) saves of a frame beside
/// its samples. All of it is known once the frame's tiles are parsed.
#[derive(Debug)]
pub(crate) struct Saved {
    /// The CDF arrays `save_cdfs` saves, counts included.
    pub(crate) cdfs: Box<Cdfs>,
    /// `SavedRefFrames` and `SavedMvs` at the odd rows and columns, the
    /// only ones the decoding process reads: entry `y8 * (MiCols >> 1) + x8`
    /// is the 4x4 block at row `2 * y8 + 1` and column `2 * x8 + 1`.
    pub(crate) mvs: Vec<SavedMv>,
    /// `SavedSegmentIds`, `MiRows` rows of `MiCols`; empty where they are
    /// all 0, as in a frame without segmentation.
    pub(crate) segment_ids: Vec<u8>,
}

/// The samples of a frame that has all of its memory, which goes to
/// `buffers` once nothing reads it.
#[derive(Debug)]
pub(crate) struct Final {
    /// Dropped before `back`, which then holds the only reference.
    samples: SharedFrame,
    _back: GiveBack,
}

/// Gives the samples to the buffers when it is dropped.
#[derive(Debug)]
struct GiveBack(Option<(SharedFrame, Arc<Buffers>)>);

impl Final {
    pub(crate) fn frame(samples: SharedFrame, buffers: Option<&Arc<Buffers>>) -> Final {
        let back = buffers.map(|buffers| (samples.clone(), Arc::clone(buffers)));
        Final {
            samples,
            _back: GiveBack(back),
        }
    }
}

impl Deref for Final {
    type Target = SharedFrame;

    fn deref(&self) -> &SharedFrame {
        &self.samples
    }
}

impl Drop for GiveBack {
    fn drop(&mut self) {
        if let Some((samples, buffers)) = self.0.take() {
            buffers.give_back(samples);
        }
    }
}

/// The samples of the frames of a decoder with threads that nothing reads any
/// more, for later ones to fill: memory new from the system costs a page
/// fault for each page, and the threads take them one at a time.
#[derive(Debug, Default)]
pub(crate) struct Buffers(Mutex<Idle>);

#[derive(Debug, Default)]
struct Idle {
    frames: Vec<SharedFrame>,
    /// The bytes of `frames`, and the most they may have.
    bytes: u64,
    limit: u64,
}

impl Idle {
    fn take(&mut self) -> Option<SharedFrame> {
        let samples = self.frames.pop()?;
        self.bytes -= samples.bytes();
        Some(samples)
    }
}

impl Buffers {
    fn lock(&self) -> MutexGuard<'_, Idle> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The samples of an earlier frame.
    pub(crate) fn take_frame(&self) -> Option<SharedFrame> {
        self.lock().take()
    }

    fn give_back(&self, samples: SharedFrame) {
        let mut idle = self.lock();
        let held = samples.bytes();
        if idle.bytes + held <= idle.limit {
            idle.bytes += held;
            idle.frames.push(samples);
        } else {
            drop(idle);
            drop(samples);
        }
    }

    /// Keeps no more samples than fit `limit` bytes.
    pub(crate) fn set_limit(&self, limit: u64) {
        let mut idle = self.lock();
        idle.limit = limit;
        while idle.bytes > limit && idle.take().is_some() {}
    }

    #[cfg(test)]
    pub(crate) fn limit(&self) -> u64 {
        self.lock().limit
    }

    /// The bytes of the samples kept.
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> u64 {
        let idle = self.lock();
        let kept: u64 = idle.frames.iter().map(SharedFrame::bytes).sum();
        assert_eq!(kept, idle.bytes);
        kept
    }

    /// How many frames are kept.
    #[cfg(test)]
    pub(crate) fn kept(&self) -> usize {
        self.lock().frames.len()
    }
}

/// What the reference frame update process (7.20) saves of a decoded frame
/// beside its slot's header state, shared by every slot it refreshes.
#[derive(Debug)]
pub(crate) struct Stored {
    bytes: u64,
    referenced: bool,
    progress: Mutex<Progress>,
    changed: Condvar,
}

/// The `rows` of a finished frame.
pub(crate) const EVERY_ROW: usize = usize::MAX;

#[derive(Debug, Default)]
struct Progress {
    saved: Option<Arc<Saved>>,
    /// `FrameStore`: the frame's samples, whose first `rows` luma rows, with
    /// the chroma rows beside them, are after every in-loop process.
    samples: Option<Arc<Final>>,
    rows: usize,
    failed: bool,
}

impl Stored {
    /// A frame still to decode, which holds `bytes` once it is and which no
    /// later frame reads.
    pub(crate) fn new(bytes: u64) -> Stored {
        Stored {
            bytes,
            referenced: false,
            progress: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    /// The frame of `hdr`, still to decode.
    pub(crate) fn frame(seq: &SequenceHeader, hdr: &FrameHeader) -> Stored {
        Stored {
            referenced: hdr.refresh_frame_flags != 0,
            ..Stored::new(Samples::bytes_for(seq, hdr) + Stored::saved_bytes(hdr))
        }
    }

    /// The bytes of what parsing the frame of `hdr` leaves for later ones.
    pub(crate) fn saved_bytes(hdr: &FrameHeader) -> u64 {
        if hdr.refresh_frame_flags == 0 {
            return 0;
        }
        let (rows, cols) = (u64::from(hdr.size.mi_rows), u64::from(hdr.size.mi_cols));
        let mvs = (rows >> 1) * (cols >> 1) * size_of::<SavedMv>() as u64;
        size_of::<Cdfs>() as u64 + mvs + rows * cols
    }

    /// A finished frame of `samples`.
    #[cfg(test)]
    pub(crate) fn of(samples: Samples) -> Arc<Stored> {
        let stored = Stored::new(samples.shared().bytes());
        stored.finish(Final::frame(samples.finish(), None));
        Arc::new(stored)
    }

    /// Whether a slot holds the frame, for later frames to read.
    pub(crate) fn is_referenced(&self) -> bool {
        self.referenced
    }

    /// The bytes it holds once it is decoded.
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    fn lock(&self) -> MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn update(&self, change: impl FnOnce(&mut Progress)) {
        change(&mut self.lock());
        self.changed.notify_all();
    }

    /// The frame, which a slot holds, is parsed.
    pub(crate) fn save(&self, saved: Saved) {
        debug_assert!(self.referenced);
        self.update(|p| p.saved = Some(Arc::new(saved)));
    }

    /// Gives later frames `samples`, whose rows [`Stored::publish`] says are
    /// final, to read.
    pub(crate) fn start(&self, samples: Final) {
        self.update(|p| p.samples = Some(Arc::new(samples)));
    }

    /// The first `rows` luma rows, and the chroma rows beside them, are final.
    pub(crate) fn publish(&self, rows: usize) {
        self.update(|p| p.rows = rows);
    }

    /// Every row is final: those of `samples`.
    pub(crate) fn finish(&self, samples: Final) {
        debug_assert!(samples.bytes() <= self.bytes);
        self.update(|p| {
            p.samples = Some(Arc::new(samples));
            p.rows = EVERY_ROW;
        });
    }

    /// The decoding ended before the frame did: whoever waits for it stops.
    pub(crate) fn fail(&self) {
        self.update(|p| p.failed = true);
    }

    /// Waits until `get` finds what it looks for, or the frame failed.
    fn wait<T>(&self, mut get: impl FnMut(&Progress) -> Option<T>) -> Result<T> {
        let mut p = self.lock();
        loop {
            if let Some(found) = get(&p) {
                return Ok(found);
            }
            if p.failed {
                return Err(FAILED);
            }
            p = self.changed.wait(p).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// What parsing the frame left, once it is parsed.
    pub(crate) fn saved(&self) -> Result<Arc<Saved>> {
        self.wait(|p| p.saved.clone())
    }

    /// The samples, once the frame is decoded.
    pub(crate) fn samples(&self) -> Result<Arc<Final>> {
        self.wait(|p| p.samples.clone().filter(|_| p.rows == EVERY_ROW))
    }
}

/// The rows of a reference that a frame being reconstructed knows to be
/// final, so that it takes the reference's lock only to learn of more.
#[derive(Debug)]
pub(crate) struct View {
    stored: Arc<Stored>,
    samples: Option<Arc<Final>>,
    /// How many luma rows are final.
    rows: usize,
}

#[cfg(test)]
thread_local! {
    /// Whether each prediction on this thread finds only the rows up to the
    /// last one it asks for, as if no later row were final.
    pub(crate) static EXACT_ROWS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl View {
    pub(crate) fn new(stored: &Arc<Stored>) -> View {
        View {
            stored: Arc::clone(stored),
            samples: None,
            rows: 0,
        }
    }

    /// The samples of the reference once the row `last_read` gives, of a plane
    /// whose rows are subsampled by `sub_y` and end at `last`, is final, and
    /// the last row to read there.
    pub(crate) fn find(
        &mut self,
        sub_y: usize,
        last: usize,
        last_read: impl FnOnce() -> Option<usize>,
    ) -> Result<(&SharedFrame, usize)> {
        #[cfg(test)]
        if EXACT_ROWS.get() {
            let row = last_read().ok_or(FAILED)?;
            self.samples = Some(self.stored.samples()?);
            crate::tile::tests::coverage::exact_read(row < last);
            return Ok((self.samples.as_deref().ok_or(FAILED)?, last.min(row)));
        }
        if self.rows != EVERY_ROW {
            let end = (last_read().ok_or(FAILED)? + 1) << sub_y;
            if end > self.rows {
                (self.samples, self.rows) = self.stored.wait(|p| {
                    let samples = p.samples.as_ref().filter(|_| end <= p.rows)?;
                    Some((Some(Arc::clone(samples)), p.rows))
                })?;
            }
        }
        let samples = self.samples.as_deref().ok_or(FAILED)?;
        Ok((samples, last.min((self.rows >> sub_y) - 1)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recon::Planes;

    const SIZES: [(usize, usize); 3] = [(64, 64), (32, 32), (32, 32)];

    /// Samples of `sizes`, none of them 0.
    fn frame(sizes: [(usize, usize); 3]) -> Planes<u8> {
        let mut planes = Planes::new(sizes).unwrap();
        for (plane, (_, rows)) in sizes.into_iter().enumerate() {
            for y in 0..rows {
                planes.row_mut(plane, y).unwrap().fill(7);
            }
        }
        planes
    }

    /// Samples of `sizes`, all 0, in the memory of a frame `buffers` keeps.
    fn next(buffers: &Buffers, sizes: [(usize, usize); 3]) -> Samples {
        let made = Planes::<u8>::zeroed(buffers.take_frame(), sizes).unwrap();
        assert!(made == Samples::Eight(Planes::new(sizes).unwrap()));
        made
    }

    fn address(samples: &Samples) -> *const u8 {
        match samples {
            Samples::Eight(planes) => planes.rows(0, 0..1).unwrap().as_ptr(),
            Samples::High(_) => panic!("8-bit samples"),
        }
    }

    /// A frame that ends, as [`Final::frame`] gives it to later ones.
    fn ended(samples: Samples, buffers: &Arc<Buffers>) {
        drop(Final::frame(samples.finish(), Some(buffers)));
    }

    #[test]
    fn a_frame_is_made_in_the_memory_of_one_of_its_size_and_format_with_no_sample_left() {
        let buffers = Arc::<Buffers>::default();
        buffers.set_limit(1 << 20);
        let bytes = 64 * 64 * 3 / 2;
        let first = Samples::Eight(frame(SIZES));
        let at = address(&first);
        ended(first, &buffers);
        assert_eq!((buffers.kept(), buffers.bytes()), (1, bytes));
        let again = next(&buffers, SIZES);
        assert_eq!(address(&again), at);
        assert_eq!((buffers.kept(), buffers.bytes()), (0, 0));
        ended(again, &buffers);
        let high = Planes::<u16>::zeroed(buffers.take_frame(), SIZES).unwrap();
        assert!(high == Samples::High(Planes::new(SIZES).unwrap()));
        // As many samples in planes of other sizes are not the same.
        for other in [
            [(32, 128), (16, 64), (16, 64)],
            [(32, 64), (16, 32), (16, 32)],
        ] {
            ended(Samples::Eight(frame(other)), &buffers);
            next(&buffers, SIZES);
        }
    }

    /// Another thread may take a frame at once: nothing of the one that gave
    /// it holds the samples by then.
    #[test]
    fn a_frame_given_back_can_be_written_at_once() {
        let buffers = Arc::<Buffers>::default();
        buffers.set_limit(1 << 20);
        let sizes = [(64, 1), (0, 0), (0, 0)];
        let (give, given) = std::sync::mpsc::channel::<Final>();
        std::thread::scope(|scope| {
            scope.spawn(|| given.into_iter().for_each(drop));
            let mut samples = Samples::Eight(frame(sizes));
            for _ in 0..if cfg!(miri) { 20 } else { 20_000 } {
                let at = address(&samples);
                give.send(Final::frame(samples.finish(), Some(&buffers)))
                    .unwrap();
                let idle = loop {
                    match buffers.take_frame() {
                        Some(idle) => break idle,
                        None => std::hint::spin_loop(),
                    }
                };
                samples = Planes::<u8>::zeroed(Some(idle), sizes).unwrap();
                assert_eq!(address(&samples), at);
            }
            drop(give);
        });
    }

    #[test]
    fn a_frame_something_still_reads_is_not_written_again() {
        let buffers = Arc::<Buffers>::default();
        buffers.set_limit(1 << 20);
        let samples = Samples::Eight(frame(SIZES));
        let at = address(&samples);
        let read = samples.shared();
        ended(samples, &buffers);
        assert_eq!(buffers.kept(), 1);
        assert_ne!(address(&next(&buffers, SIZES)), at);
        let SharedFrame::Eight(read) = read else {
            panic!("8-bit samples");
        };
        for y in 0..64 {
            assert_eq!(read.row(0, y, 64), Some(&[7; 64][..]));
        }
    }

    #[test]
    fn samples_kept_stay_within_the_limit() {
        let buffers = Arc::<Buffers>::default();
        let one = 64 * 64 * 3 / 2;
        buffers.set_limit(3 * one);
        for n in 1..6 {
            ended(Samples::Eight(frame(SIZES)), &buffers);
            assert_eq!(
                (buffers.kept(), buffers.bytes()),
                (n.min(3), n.min(3) as u64 * one)
            );
        }
        buffers.set_limit(2 * one - 1);
        assert_eq!((buffers.kept(), buffers.bytes()), (1, one));
        buffers.set_limit(0);
        assert_eq!((buffers.kept(), buffers.bytes()), (0, 0));
        ended(Samples::Eight(frame(SIZES)), &buffers);
        assert_eq!(buffers.kept(), 0);
    }

    /// The value of the row that is read last, or the error, and the last row
    /// to read.
    fn read(view: &mut View, sub_y: usize, last: usize, row: usize) -> Result<(usize, usize)> {
        let (samples, end) = view.find(sub_y, last, || Some(row))?;
        let SharedFrame::Eight(planes) = samples else {
            panic!("8-bit samples");
        };
        let samples = planes.row(sub_y, row, 32).unwrap();
        assert!(samples.iter().all(|s| *s == samples[0]));
        Ok((samples[0].into(), end))
    }

    #[test]
    fn rows_are_read_as_soon_as_they_are_final_and_no_others() {
        let stored = Arc::new(Stored::new(1 << 20));
        let mut planes = Planes::<u8>::new(SIZES).unwrap();
        let mut view = View::new(&stored);
        stored.start(Final::frame(SharedFrame::Eight(planes.shared()), None));
        std::thread::scope(|scope| {
            let reader = scope.spawn(move || {
                for y in 0..64 {
                    let (value, end) = read(&mut view, 0, 63, y).unwrap();
                    assert_eq!(value, y + 1);
                    assert!((y..64).contains(&end), "{y} {end}");
                    let (value, end) = read(&mut view, 1, 31, y / 2).unwrap();
                    assert_eq!(value, y / 2 + 1);
                    assert!((y / 2..32).contains(&end), "{y} {end}");
                }
            });
            for end in (8..=64).step_by(8) {
                for (plane, rows) in [(0, end - 8..end), (1, end / 2 - 4..end / 2)] {
                    for y in rows {
                        planes.row_mut(plane, y).unwrap().fill(y as u8 + 1);
                    }
                }
                planes.finish_rows([end, end / 2, end / 2]);
                stored.publish(end);
            }
            reader.join().unwrap();
        });
        assert!(planes.row_mut(0, 63).is_none());
    }

    #[test]
    fn a_frame_that_fails_wakes_its_readers_and_keeps_the_rows_they_have() {
        let stored = Arc::new(Stored::new(1 << 20));
        let mut planes = frame(SIZES);
        planes.finish_rows([16, 8, 8]);
        stored.start(Final::frame(SharedFrame::Eight(planes.shared()), None));
        stored.publish(16);
        let mut view = View::new(&stored);
        assert_eq!(read(&mut view, 0, 63, 15), Ok((7, 15)));
        std::thread::scope(|scope| {
            let reader = scope.spawn(move || {
                assert_eq!(read(&mut view, 0, 63, 16), Err(FAILED));
                assert_eq!(read(&mut view, 1, 31, 8), Err(FAILED));
                assert_eq!(read(&mut view, 1, 31, 7), Ok((7, 7)));
                assert_eq!(read(&mut view, 0, 63, 15), Ok((7, 15)));
            });
            drop(planes);
            stored.fail();
            drop(stored);
            reader.join().unwrap();
        });
    }
}
