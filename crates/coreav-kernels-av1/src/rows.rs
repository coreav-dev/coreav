//! Samples that one thread writes from the first to the last while others
//! read those it is done with, all in the same memory.
//!
//! The samples before a count are final and are only read; those from it on
//! belong to the one [`SampleWriter`]. The count only grows while anything
//! else holds the samples, so no sample is ever both written and read.

use std::cell::UnsafeCell;
use std::collections::TryReserveError;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::Pixel;

/// The samples a [`SampleWriter`] writes, as others read them.
#[derive(Debug)]
pub struct SharedSamples<P> {
    samples: Vec<UnsafeCell<P>>,
    /// How many samples, from the first on, are final.
    done: AtomicUsize,
}

// SAFETY: a shared `SharedSamples` gives out only the first `done` samples,
// and only to read. The samples after them are reached through the one
// `SampleWriter` alone, and `done` never falls while the samples are shared.
unsafe impl<P: Send + Sync> Sync for SharedSamples<P> {}

impl<P: Pixel> SharedSamples<P> {
    /// The samples that are final.
    pub fn done(&self) -> &[P] {
        // Pairs with the release in `SampleWriter::finish`: the writes of the
        // samples it counts are visible here.
        let done = self.done.load(Ordering::Acquire);
        // SAFETY: `done` is at most the number of samples, which are all
        // initialized, and `UnsafeCell<P>` has the layout of `P`. `self` keeps
        // them allocated, and the first `done` are not written while it is
        // borrowed: the writer reaches only those after them.
        unsafe { core::slice::from_raw_parts(self.samples.as_ptr().cast(), done) }
    }

    /// How many samples there are, final or not.
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// Whether there is no sample.
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
}

/// The only access to samples that are not final yet, and the only way to
/// make them final.
#[derive(Debug)]
pub struct SampleWriter<P>(Arc<SharedSamples<P>>);

impl<P: Pixel> SampleWriter<P> {
    /// `len` samples, all 0 and none of them final.
    pub fn new(len: usize) -> Result<Self, TryReserveError> {
        let mut samples = Vec::new();
        samples.try_reserve_exact(len)?;
        samples.resize_with(len, UnsafeCell::default);
        Ok(SampleWriter(Arc::new(SharedSamples {
            samples,
            done: AtomicUsize::new(0),
        })))
    }

    /// `samples` to write again, none of them final and all as they were, or
    /// `None` when something else still holds them.
    pub fn again(mut samples: Arc<SharedSamples<P>>) -> Option<Self> {
        *Arc::get_mut(&mut samples)?.done.get_mut() = 0;
        Some(SampleWriter(samples))
    }

    /// The samples, for others to read as they become final.
    pub fn shared(&self) -> Arc<SharedSamples<P>> {
        Arc::clone(&self.0)
    }

    /// Makes the first `done` samples final. Those that are stay so.
    pub fn finish(&mut self, done: usize) {
        let done = done.min(self.0.len()).max(self.first_open());
        self.0.done.store(done, Ordering::Release);
    }

    /// How many samples are final: the index of the first of
    /// [`SampleWriter::open`].
    pub fn first_open(&self) -> usize {
        self.0.done.load(Ordering::Relaxed)
    }

    /// The samples that are not final.
    pub fn open(&mut self) -> &mut [P] {
        let first = self.first_open();
        let open = self.0.samples.get(first..).unwrap_or_default();
        // SAFETY: `open` is a slice of initialized samples whose `UnsafeCell`
        // allows writes through a shared reference. Others read only samples
        // before `done`, which are not in it, `self` is the only
        // writer, and the slice borrows `self` mutably, so nothing else
        // reaches these samples while it is in use.
        unsafe { core::slice::from_raw_parts_mut(UnsafeCell::raw_get(open.as_ptr()), open.len()) }
    }

    /// Every sample, final or not.
    pub fn all(&self) -> &[P] {
        let samples = &self.0.samples;
        // SAFETY: as in `SharedSamples::done`, for every sample: only `self`
        // writes, through a mutable borrow, which cannot exist beside this one.
        unsafe { core::slice::from_raw_parts(samples.as_ptr().cast(), samples.len()) }
    }
}

#[cfg(test)]
mod tests;
