//! A decoded frame as later frames read it, while a thread may still be
//! decoding it: first what parsing it left for frames to parse from, then
//! its samples, in runs of rows as they become final.

use std::ops::{Deref, Range};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::cdf::Cdfs;
use crate::error::{Error, LimitKind, Result};
use crate::frame::FrameHeader;
use crate::recon::Samples;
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

/// Final rows of a frame that is still being decoded.
#[derive(Debug)]
pub(crate) struct Run {
    /// The luma rows it holds, with the chroma rows beside them.
    pub(crate) rows: Range<usize>,
    pub(crate) samples: Final,
}

/// Final samples, of a whole frame or of a run of its rows, which go to
/// `buffers` once nothing reads them.
#[derive(Debug)]
pub(crate) struct Final {
    samples: Samples,
    kind: Kind,
    /// The bytes `buffers` counts in use for it.
    used: u64,
    buffers: Option<Arc<Buffers>>,
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Frame,
    Run,
}

impl Final {
    /// The samples of a whole frame.
    pub(crate) fn frame(samples: Samples, buffers: Option<&Arc<Buffers>>) -> Final {
        Final {
            samples,
            kind: Kind::Frame,
            used: 0,
            buffers: buffers.cloned(),
        }
    }

    /// Changes its samples with `copy`.
    pub(crate) fn fill(&mut self, copy: impl FnOnce(Samples) -> Result<Samples>) -> Result<()> {
        self.samples = copy(core::mem::replace(&mut self.samples, Samples::none()))?;
        Ok(())
    }
}

impl Deref for Final {
    type Target = Samples;

    fn deref(&self) -> &Samples {
        &self.samples
    }
}

impl Drop for Final {
    fn drop(&mut self) {
        if let Some(buffers) = &self.buffers {
            let samples = core::mem::replace(&mut self.samples, Samples::none());
            buffers.give_back(samples, self.kind, self.used);
        }
    }
}

/// The samples of the frames and runs of a decoder with threads that nothing
/// reads any more, for later ones to fill: memory new from the system costs
/// a page fault for each page, and the threads take them one at a time.
#[derive(Debug, Default)]
pub(crate) struct Buffers(Mutex<Idle>);

#[derive(Debug, Default)]
struct Idle {
    frames: Vec<Samples>,
    runs: Vec<Samples>,
    /// The bytes of `frames` and `runs`, those of the runs in use, and the
    /// most all of them may have for samples nothing reads to be kept.
    bytes: u64,
    used: u64,
    limit: u64,
}

impl Idle {
    fn take(&mut self, kind: Kind) -> Samples {
        let samples = match kind {
            Kind::Frame => self.frames.pop(),
            Kind::Run => self.runs.pop(),
        };
        let samples = samples.unwrap_or(Samples::none());
        self.bytes -= samples.allocated();
        samples
    }

    fn trim(&mut self) {
        for kind in [Kind::Frame, Kind::Run] {
            while self.bytes + self.used > self.limit && self.take(kind).allocated() > 0 {}
        }
    }
}

impl Buffers {
    fn lock(&self) -> MutexGuard<'_, Idle> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The samples of an earlier frame, or none.
    pub(crate) fn take_frame(&self) -> Samples {
        self.lock().take(Kind::Frame)
    }

    /// The samples of an earlier run that took `bytes`, or none, for one that
    /// takes as many.
    pub(crate) fn take_run(self: &Arc<Self>, bytes: u64) -> Final {
        let mut idle = self.lock();
        if let Some(i) = idle.runs.iter().rposition(|r| r.allocated() == bytes) {
            let last = idle.runs.len() - 1;
            idle.runs.swap(i, last);
        }
        let samples = idle.take(Kind::Run);
        idle.used += bytes;
        idle.trim();
        drop(idle);
        let same = samples.allocated() == bytes;
        Final {
            samples: if same { samples } else { Samples::none() },
            kind: Kind::Run,
            used: bytes,
            buffers: Some(Arc::clone(self)),
        }
    }

    fn give_back(&self, samples: Samples, kind: Kind, used: u64) {
        let mut idle = self.lock();
        idle.used -= used;
        let held = samples.allocated();
        if held > 0 && idle.bytes + idle.used + held <= idle.limit {
            idle.bytes += held;
            match kind {
                Kind::Frame => idle.frames.push(samples),
                Kind::Run => idle.runs.push(samples),
            }
        } else {
            drop(idle);
            drop(samples);
        }
    }

    /// Keeps no more samples than fit `limit` bytes with the runs in use.
    pub(crate) fn set_limit(&self, limit: u64) {
        let mut idle = self.lock();
        idle.limit = limit;
        idle.trim();
    }

    #[cfg(test)]
    pub(crate) fn limit(&self) -> u64 {
        self.lock().limit
    }

    /// The bytes of the samples kept, and those of the runs in use.
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> (u64, u64) {
        let idle = self.lock();
        let kept = idle.frames.iter().chain(&idle.runs);
        let kept: u64 = kept.map(Samples::allocated).sum();
        assert_eq!(kept, idle.bytes);
        (kept, idle.used)
    }

    /// How many frames and runs are kept.
    #[cfg(test)]
    pub(crate) fn kept(&self) -> (usize, usize) {
        let idle = self.lock();
        (idle.frames.len(), idle.runs.len())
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

#[derive(Debug, Default)]
struct Progress {
    saved: Option<Arc<Saved>>,
    /// Consecutive runs from row 0, until `samples` replaces them.
    runs: Vec<Arc<Run>>,
    /// `FrameStore`: the frame's samples after every in-loop process.
    samples: Option<Arc<Final>>,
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
        let samples = Samples::bytes_for(seq, hdr);
        if hdr.refresh_frame_flags == 0 {
            return Stored::new(samples);
        }
        let (rows, cols) = (u64::from(hdr.size.mi_rows), u64::from(hdr.size.mi_cols));
        let mvs = (rows >> 1) * (cols >> 1) * size_of::<SavedMv>() as u64;
        Stored {
            referenced: true,
            ..Stored::new(samples + size_of::<Cdfs>() as u64 + mvs + rows * cols)
        }
    }

    /// A finished frame of `samples`.
    #[cfg(test)]
    pub(crate) fn of(samples: Samples) -> Arc<Stored> {
        let stored = Stored::new(samples.bytes());
        stored.finish(Final::frame(samples, None));
        Arc::new(stored)
    }

    /// Puts the finished frame back in runs of 64 luma rows, the first one 8
    /// rows shorter, as a frame reads those of one still being decoded.
    #[cfg(test)]
    pub(crate) fn split(&self, sub_y: usize) {
        let samples = self.samples().unwrap_or_else(|e| panic!("{e}"));
        let height = samples.sizes()[0].1;
        let buffers = Arc::default();
        let mut start = 0;
        for end in (56..height).step_by(64).chain([height]) {
            let planes = [0, sub_y, sub_y].map(|sub| start >> sub..end >> sub);
            let run = match &**samples {
                Samples::Eight(p) => p.run(start..end, planes, &buffers),
                Samples::High(p) => p.run(start..end, planes, &buffers),
            };
            self.publish(run.unwrap()).unwrap();
            start = end;
        }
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

    /// The frame is parsed.
    pub(crate) fn save(&self, saved: Saved) {
        if self.referenced {
            self.update(|p| p.saved = Some(Arc::new(saved)));
        }
    }

    /// Adds the run after the last one.
    pub(crate) fn publish(&self, run: Run) -> Result<()> {
        let mut p = self.lock();
        p.runs
            .try_reserve(1)
            .map_err(|_| Error::Limit(LimitKind::Memory))?;
        p.runs.push(Arc::new(run));
        drop(p);
        self.changed.notify_all();
        Ok(())
    }

    /// Every row is final.
    pub(crate) fn finish(&self, samples: Final) {
        debug_assert!(samples.bytes() <= self.bytes);
        self.update(|p| {
            p.samples = Some(Arc::new(samples));
            p.runs = Vec::new();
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
        self.wait(|p| p.samples.clone())
    }
}

/// The rows of a reference that a frame being reconstructed knows to be
/// final, so that it takes the reference's lock only to learn of more.
#[derive(Debug)]
pub(crate) struct View {
    stored: Arc<Stored>,
    runs: Vec<Arc<Run>>,
    samples: Option<Arc<Final>>,
}

/// The samples one prediction reads of a plane, inside the reference:
/// columns `x0` to `x1` of rows `y0` to `y1`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Area {
    pub(crate) x0: usize,
    pub(crate) x1: usize,
    pub(crate) y0: usize,
    pub(crate) y1: usize,
}

/// Where a prediction finds an [`Area`]: `samples` holds it with column `x`
/// and row `y` of the reference first, and `last_x` and `last_y` are the
/// last column and row to read there.
pub(crate) struct Found<'a> {
    pub(crate) samples: &'a Samples,
    pub(crate) x: usize,
    pub(crate) y: usize,
    pub(crate) last_x: usize,
    pub(crate) last_y: usize,
}

impl View {
    pub(crate) fn new(stored: &Arc<Stored>) -> View {
        View {
            stored: Arc::clone(stored),
            runs: Vec::new(),
            samples: None,
        }
    }

    /// The samples `area` of `plane`, whose rows are subsampled by `sub_y`
    /// and whose last column and row are `last`, once they are final: in the
    /// finished frame, in the run that has all of them, or else copied into
    /// `window`.
    pub(crate) fn find<'a>(
        &'a mut self,
        plane: usize,
        sub_y: usize,
        last: (usize, usize),
        area: impl FnOnce() -> Option<Area>,
        window: &'a mut Option<Samples>,
    ) -> Result<Found<'a>> {
        let area = if self.samples.is_none() {
            let area = area().ok_or(FAILED)?;
            self.wait((area.y1 + 1) << sub_y)?;
            area
        } else {
            Area::default()
        };
        if let Some(samples) = self.samples.as_deref() {
            return Ok(Found {
                samples,
                x: 0,
                y: 0,
                last_x: last.0,
                last_y: last.1,
            });
        }
        let rows = |run: &Run| run.rows.start >> sub_y..run.rows.end >> sub_y;
        let first = self.runs.partition_point(|run| rows(run).end <= area.y0);
        let runs = self.runs.get(first..).unwrap_or_default();
        let run = runs.first().ok_or(FAILED)?;
        let held = rows(run);
        #[cfg(test)]
        crate::tile::tests::coverage::run_read(area.y1 >= held.end);
        if area.y1 < held.end {
            return Ok(Found {
                samples: &run.samples,
                x: 0,
                y: held.start,
                last_x: last.0,
                last_y: last.1.min(held.end - 1) - held.start,
            });
        }
        let window = window.get_or_insert_with(|| run.samples.empty());
        window.start_window(plane, area.x1 + 1 - area.x0)?;
        for run in runs {
            let held = rows(run);
            let (from, to) = (area.y0.max(held.start), (area.y1 + 1).min(held.end));
            for y in from..to {
                window.push_row(plane, &run.samples, y - held.start, area.x0..area.x1 + 1)?;
            }
        }
        Ok(Found {
            samples: window,
            x: area.x0,
            y: area.y0,
            last_x: area.x1 - area.x0,
            last_y: area.y1 - area.y0,
        })
    }

    /// Waits until the luma rows above `end` are final.
    fn wait(&mut self, end: usize) -> Result<()> {
        let known = self.runs.last().map_or(0, |run| run.rows.end);
        if self.samples.is_some() || end <= known {
            return Ok(());
        }
        let (stored, runs) = (&self.stored, &mut self.runs);
        self.samples = stored.wait(|p| {
            if p.runs.last().is_some_and(|run| end <= run.rows.end) {
                runs.extend(p.runs.iter().skip(runs.len()).cloned());
                return Some(None);
            }
            p.samples.clone().map(Some)
        })?;
        if self.samples.is_some() {
            self.runs = Vec::new();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recon::Planes;

    fn frame(width: usize, first: u8) -> Planes<u8> {
        let mut planes = Planes::new([(width, 64), (width / 2, 32), (width / 2, 32)]).unwrap();
        for (plane, height) in [(0, 64), (1, 32), (2, 32)] {
            for y in 0..height {
                planes.row_mut(plane, y).unwrap().fill(first + y as u8);
            }
        }
        planes
    }

    fn run(from: &Planes<u8>, rows: Range<usize>, buffers: &Arc<Buffers>) -> Run {
        let chroma = rows.start / 2..rows.end / 2;
        let planes = [rows.clone(), chroma.clone(), chroma];
        from.run(rows, planes, buffers).unwrap()
    }

    /// The first sample of each row of `plane` of `run`.
    fn first(run: &Run, plane: usize, width: usize) -> Vec<u8> {
        let Samples::Eight(planes) = &*run.samples else {
            panic!("8-bit rows");
        };
        let height = planes.size(plane).unwrap().1;
        (0..height)
            .map(|y| {
                let row = planes.row(plane, y, width).unwrap();
                assert!(row.iter().all(|s| *s == row[0]));
                row[0]
            })
            .collect()
    }

    #[test]
    fn a_run_fills_the_samples_of_one_nothing_reads_and_holds_only_its_own() {
        let buffers = Arc::<Buffers>::default();
        buffers.set_limit(1 << 20);
        let (wide, narrow) = (frame(64, 0), frame(32, 100));
        let bytes = |rows: u64| 64 * rows + 2 * 32 * rows / 2;
        drop(run(&wide, 0..56, &buffers));
        assert_eq!(buffers.bytes(), (bytes(56), 0));
        let long = run(&wide, 8..64, &buffers);
        assert_eq!(buffers.bytes(), (0, bytes(56)));
        let short = run(&wide, 60..64, &buffers);
        assert_eq!(buffers.bytes(), (0, bytes(60)));
        assert_eq!(first(&long, 0, 64), (8..64).collect::<Vec<_>>());
        assert_eq!(first(&short, 2, 32), [30, 31]);
        drop(long);
        // Nor do four rows take the memory of 56.
        let short = [short, run(&wide, 2..6, &buffers)];
        assert_eq!(buffers.bytes(), (0, bytes(8)));
        assert_eq!(short[1].samples.allocated(), bytes(4));
        assert_eq!(first(&short[1], 0, 64), [2, 3, 4, 5]);
        assert_eq!(first(&short[1], 1, 32), [1, 2]);
        drop(short);
        // The samples of rows of another length are freed, not cut up.
        let other = run(&narrow, 0..4, &buffers);
        assert_eq!(first(&other, 0, 32), [100, 101, 102, 103]);
        drop(other);
        let (kept, used) = buffers.bytes();
        assert!(kept < bytes(8) && used == 0, "{kept} {used}");
        buffers.set_limit(0);
        buffers.set_limit(1 << 20);
        // The memory of a run of the same size is found under another's.
        let both = [run(&wide, 0..4, &buffers), run(&wide, 0..8, &buffers)];
        drop(both);
        let four = run(&wide, 4..8, &buffers);
        assert_eq!(buffers.bytes(), (bytes(8), bytes(4)));
        assert_eq!(first(&four, 0, 64), [4, 5, 6, 7]);
        // Six rows of 4:2:2 take as many bytes as eight of 4:2:0.
        let tall = Planes::<u8>::new([(64, 64), (32, 64), (32, 64)]).unwrap();
        let six = tall.run(0..6, [0..6, 0..6, 0..6], &buffers).unwrap();
        assert_eq!(buffers.bytes(), (0, bytes(12)));
        assert_eq!(six.samples.allocated(), bytes(8));
        for (plane, width) in [(0, 64), (1, 32), (2, 32)] {
            assert_eq!(first(&six, plane, width), [0; 6]);
        }
    }

    /// Runs of every shape that takes as many bytes as another's, each made
    /// in the memory of the other.
    #[test]
    fn a_run_in_the_memory_of_one_of_another_shape_holds_only_its_own() {
        let mut shapes = Vec::new();
        for w in (8..=128).step_by(8) {
            for h in [8, 16, 48, 56, 64] {
                for chroma in [(w / 2, h / 2), (w / 2, h), (w, h), (0, 0)] {
                    shapes.push([(w, h), chroma, chroma]);
                }
            }
        }
        let bytes = |s: &[(usize, usize); 3]| s.iter().map(|p| p.0 * p.1).sum::<usize>();
        let mut others = 0;
        for first in &shapes {
            for second in shapes.iter().filter(|s| bytes(s) == bytes(first)) {
                let buffers = Arc::<Buffers>::default();
                buffers.set_limit(1 << 20);
                let run = |sizes: &[(usize, usize); 3]| {
                    let planes = Planes::<u8>::new(*sizes).unwrap();
                    let rows = sizes.map(|(_, h)| 0..h);
                    planes.run(rows[0].clone(), rows, &buffers).unwrap()
                };
                drop(run(first));
                let made = run(second);
                assert_eq!(made.samples.sizes(), *second);
                let held = made.samples.allocated();
                assert_eq!(held, bytes(second) as u64, "{first:?} {second:?}");
                drop(made);
                assert_eq!(buffers.bytes(), (held, 0));
                others += usize::from(first != second);
            }
        }
        assert!(others > 100, "{others}");
    }

    #[test]
    fn samples_kept_and_in_use_stay_within_the_limit() {
        let buffers = Arc::<Buffers>::default();
        let planes = frame(64, 0);
        let one = 64 * 8 + 2 * 32 * 4;
        buffers.set_limit(3 * one);
        let runs: Vec<_> = (0..5).map(|_| run(&planes, 0..8, &buffers)).collect();
        assert_eq!(buffers.bytes(), (0, 5 * one));
        for (left, run) in (0..5).rev().zip(runs) {
            drop(run);
            assert_eq!(buffers.bytes(), ((3 - left.min(3)) * one, left * one));
        }
        let used = run(&planes, 0..8, &buffers);
        buffers.set_limit(2 * one);
        assert_eq!(buffers.bytes(), (one, one));
        buffers.set_limit(0);
        assert_eq!(buffers.bytes(), (0, one));
        drop(used);
        assert_eq!(buffers.bytes(), (0, 0));
    }

    /// A frame that ends, as [`Final::frame`] gives it to later ones.
    fn ended(samples: Samples, buffers: &Arc<Buffers>) {
        drop(Final::frame(samples, Some(buffers)));
    }

    #[test]
    fn a_frame_is_made_in_the_memory_of_one_of_its_size_and_format_with_no_sample_left() {
        let buffers = Arc::<Buffers>::default();
        buffers.set_limit(1 << 20);
        let sizes = [(64, 64), (32, 32), (32, 32)];
        let planes = frame(64, 1);
        let bytes = planes.bytes();
        let at = planes.row(0, 0, 1).unwrap().as_ptr();
        ended(Samples::Eight(planes), &buffers);
        assert_eq!((buffers.kept(), buffers.bytes()), ((1, 0), (bytes, 0)));
        let Samples::Eight(again) = Planes::<u8>::zeroed(buffers.take_frame(), sizes).unwrap()
        else {
            panic!("8-bit samples");
        };
        assert_eq!(again.row(0, 0, 1).unwrap().as_ptr(), at);
        assert_eq!(again, Planes::new(sizes).unwrap());
        assert_eq!((buffers.kept(), buffers.bytes()), ((0, 0), (0, 0)));
        for idle in [Samples::Eight(frame(32, 1)), Samples::Eight(again)] {
            ended(idle, &buffers);
            let high = Planes::<u16>::zeroed(buffers.take_frame(), sizes).unwrap();
            assert_eq!(high, Samples::High(Planes::new(sizes).unwrap()));
        }
        ended(Samples::Eight(frame(32, 1)), &buffers);
        let eight = Planes::<u8>::zeroed(buffers.take_frame(), sizes).unwrap();
        assert_eq!(eight, Samples::Eight(Planes::new(sizes).unwrap()));
        // Frames and runs share the limit, and never each other's memory.
        ended(eight, &buffers);
        let used = run(&frame(64, 0), 0..64, &buffers);
        assert_eq!((buffers.kept(), buffers.bytes()), ((1, 0), (bytes, bytes)));
        buffers.set_limit(2 * bytes - 1);
        assert_eq!((buffers.kept(), buffers.bytes()), ((0, 0), (0, bytes)));
        ended(Samples::Eight(frame(64, 0)), &buffers);
        assert_eq!(buffers.kept(), (0, 0));
        drop(used);
        ended(Samples::Eight(frame(64, 0)), &buffers);
        assert_eq!((buffers.kept(), buffers.bytes()), ((0, 1), (bytes, 0)));
        // As many samples in planes of other sizes are not the same.
        let tall = Planes::<u8>::new([(32, 128), (16, 64), (16, 64)]).unwrap();
        assert_eq!(tall.bytes(), bytes);
        let again = Planes::<u8>::zeroed(Samples::Eight(tall), sizes).unwrap();
        assert_eq!(again, Samples::Eight(Planes::new(sizes).unwrap()));
    }

    #[test]
    fn a_run_in_new_memory_leaves_no_more_kept_than_the_limit() {
        let buffers = Arc::<Buffers>::default();
        let small = frame(32, 0).bytes();
        buffers.set_limit(4 * small);
        for _ in 0..4 {
            ended(Samples::Eight(frame(32, 0)), &buffers);
        }
        assert_eq!((buffers.kept(), buffers.bytes()), ((4, 0), (4 * small, 0)));
        let used = run(&frame(64, 0), 0..64, &buffers);
        assert_eq!(buffers.bytes().1, 2 * small);
        assert_eq!((buffers.kept(), buffers.bytes().0), ((2, 0), 2 * small));
        drop(used);
    }

    #[test]
    fn a_run_that_cannot_be_copied_leaves_nothing_in_use() {
        let buffers = Arc::<Buffers>::default();
        buffers.set_limit(1 << 20);
        let planes = frame(64, 0);
        drop(run(&planes, 0..8, &buffers));
        assert!(
            planes
                .run(60..70, [60..70, 30..35, 30..35], &buffers)
                .is_err()
        );
        assert_eq!(buffers.bytes().1, 0);
    }
}
