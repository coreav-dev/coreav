//! A decoded frame as later frames read it, while a thread may still be
//! decoding it: first what parsing it left for frames to parse from, then
//! its samples, in runs of rows as they become final.

use std::ops::Range;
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
    /// `SavedSegmentIds`, `MiRows` rows of `MiCols`.
    pub(crate) segment_ids: Vec<u8>,
}

/// Final rows of a frame that is still being decoded.
#[derive(Debug)]
pub(crate) struct Run {
    /// The luma rows it holds, with the chroma rows beside them.
    pub(crate) rows: Range<usize>,
    pub(crate) samples: Samples,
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
    samples: Option<Arc<Samples>>,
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
        stored.finish(Arc::new(samples));
        Arc::new(stored)
    }

    /// Puts the finished frame back in runs of 64 luma rows, the first one 8
    /// rows shorter, as a frame reads those of one still being decoded.
    #[cfg(test)]
    pub(crate) fn split(&self, sub_y: usize) {
        let samples = self.samples().unwrap_or_else(|e| panic!("{e}"));
        let height = samples.sizes()[0].1;
        let mut start = 0;
        for end in (56..height).step_by(64).chain([height]) {
            let planes = [0, sub_y, sub_y].map(|sub| start >> sub..end >> sub);
            let samples = match &*samples {
                Samples::Eight(p) => Samples::Eight(p.copy_rows(planes).unwrap()),
                Samples::High(p) => Samples::High(p.copy_rows(planes).unwrap()),
            };
            let rows = start..end;
            self.publish(Run { rows, samples }).unwrap();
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
    pub(crate) fn finish(&self, samples: Arc<Samples>) {
        debug_assert!(samples.bytes() <= self.bytes);
        self.update(|p| {
            p.samples = Some(samples);
            p.runs = Vec::new();
        });
    }

    /// The decoding ended before the frame did: whoever waits for it stops.
    pub(crate) fn fail(&self) {
        self.update(|p| p.failed = true);
    }

    /// Waits until `get` finds what it looks for, or the frame failed.
    fn wait<T>(&self, cause: usize, mut get: impl FnMut(&Progress) -> Option<T>) -> Result<T> {
        let mut p = self.lock();
        loop {
            if let Some(found) = get(&p) {
                return Ok(found);
            }
            if p.failed {
                return Err(FAILED);
            }
            p = crate::counts::timed(cause, || {
                crate::counts::WAITS[crate::counts::BLOCKED]
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.changed.wait(p).unwrap_or_else(PoisonError::into_inner)
            });
        }
    }

    /// What parsing the frame left, once it is parsed.
    pub(crate) fn saved(&self) -> Result<Arc<Saved>> {
        self.wait(crate::counts::SAVED, |p| p.saved.clone())
    }

    /// The samples, once the frame is decoded.
    pub(crate) fn samples(&self) -> Result<Arc<Samples>> {
        self.wait(crate::counts::FRAME, |p| p.samples.clone())
    }
}

/// The rows of a reference that a frame being reconstructed knows to be
/// final, so that it takes the reference's lock only to learn of more.
#[derive(Debug)]
pub(crate) struct View {
    stored: Arc<Stored>,
    runs: Vec<Arc<Run>>,
    samples: Option<Arc<Samples>>,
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
        self.samples = stored.wait(crate::counts::ROWS, |p| {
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
