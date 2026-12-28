use super::{Memory, RetainedPicture, plane::ReferencePlane};
use crate::{Error, Result};
use coreav_kernels_hevc::{BitDepth, Sample};
use std::sync::Arc;

/// Buffers that a picture holds in the sample type of its bit depth.
pub(crate) trait Buffers {
    type Of<S: Sample>;
}

/// Buffers of 8-bit samples for a depth of 8, or of 16-bit samples for a depth of 10.
///
/// A picture chooses once, when it is allocated. Code that touches samples is generic over
/// [`Stored`], and `with_samples!` calls it with the type that a picture holds.
pub(crate) enum Storage<B: Buffers> {
    Bytes(B::Of<u8>),
    Words(B::Of<u16>),
}

/// A sample type that a picture can be held in.
pub(crate) trait Stored: Sample {
    fn store<B: Buffers>(buffers: B::Of<Self>) -> Storage<B>;

    /// The buffers, or an error if the picture holds the other type, which is a decoder bug.
    fn get<B: Buffers>(storage: &Storage<B>) -> Result<&B::Of<Self>>;

    /// The buffers, or an error if the picture holds the other type, which is a decoder bug.
    fn get_mut<B: Buffers>(storage: &mut Storage<B>) -> Result<&mut B::Of<Self>>;
}

const OTHER_TYPE: Error = Error::Internal("sample_storage");

macro_rules! stored {
    ($sample:ty, $variant:ident) => {
        impl Stored for $sample {
            #[inline(always)]
            fn store<B: Buffers>(buffers: B::Of<Self>) -> Storage<B> {
                Storage::$variant(buffers)
            }

            #[inline(always)]
            fn get<B: Buffers>(storage: &Storage<B>) -> Result<&B::Of<Self>> {
                match storage {
                    Storage::$variant(buffers) => Ok(buffers),
                    _ => Err(OTHER_TYPE),
                }
            }

            #[inline(always)]
            fn get_mut<B: Buffers>(storage: &mut Storage<B>) -> Result<&mut B::Of<Self>> {
                match storage {
                    Storage::$variant(buffers) => Ok(buffers),
                    _ => Err(OTHER_TYPE),
                }
            }
        }
    };
}

stored!(u8, Bytes);
stored!(u16, Words);

/// Evaluates `$work` with `$sample` as the type that `$storage` holds.
macro_rules! with_samples {
    ($storage:expr, $sample:ident => $work:expr) => {
        match $storage {
            $crate::reconstruction::storage::Storage::Bytes(_) => {
                type $sample = u8;
                $work
            }
            $crate::reconstruction::storage::Storage::Words(_) => {
                type $sample = u16;
                $work
            }
        }
    };
}

/// Evaluates `$work` with `$buffers` bound to what `$storage` holds.
macro_rules! with_buffers {
    ($storage:expr, $buffers:pat => $work:expr) => {
        match $storage {
            $crate::reconstruction::storage::Storage::Bytes($buffers) => $work,
            $crate::reconstruction::storage::Storage::Words($buffers) => $work,
        }
    };
}

pub(crate) use {with_buffers, with_samples};

/// The bytes of a sample in a picture of this bit depth.
pub(crate) fn sample_size(bit_depth: u32) -> usize {
    #[cfg(test)]
    if WIDE.get() {
        return 2;
    }
    if bit_depth == 8 { 1 } else { 2 }
}

#[cfg(test)]
thread_local! {
    /// Holds 8-bit video in 16-bit samples, to compare both types.
    pub(crate) static WIDE: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// The Y, Cb and Cr samples of a picture that is being decoded.
pub(crate) struct Components;

impl Buffers for Components {
    type Of<S: Sample> = [Vec<S>; 3];
}

pub(crate) type Planes = Storage<Components>;

/// The Y, Cb and Cr samples of a picture that others predict from.
pub(crate) struct ReferenceComponents;

impl Buffers for ReferenceComponents {
    type Of<S: Sample> = [ReferencePlane<S>; 3];
}

pub(crate) type ReferencePlanes = Storage<ReferenceComponents>;

impl RetainedPicture {
    /// The samples of a picture held in bytes, to keep without copying them.
    pub(crate) fn share(&self) -> Option<[Arc<Vec<u8>>; 3]> {
        self.planes.share()
    }

    /// Whether nothing else refers to the samples.
    pub(super) fn is_unshared(&mut self) -> bool {
        self.planes.is_unshared()
    }
}

/// Borrowed Y, Cb and Cr samples.
pub(crate) struct Borrowed<'a>(core::marker::PhantomData<&'a ()>);

impl<'a> Buffers for Borrowed<'a> {
    type Of<S: Sample> = [&'a [S]; 3];
}

pub(crate) type PlaneViews<'a> = Storage<Borrowed<'a>>;

/// The samples of one block.
pub(crate) struct Block;

impl Buffers for Block {
    type Of<S: Sample> = Vec<S>;
}

impl Planes {
    /// Allocates zeroed samples of `size` bytes.
    pub(super) fn allocate(
        memory: &mut Memory<'_>,
        lengths: [usize; 3],
        size: usize,
    ) -> Result<Self> {
        fn zeroed<S: Stored>(memory: &mut Memory<'_>, lengths: [usize; 3]) -> Result<Planes> {
            let [y, cb, cr] = lengths;
            Ok(S::store([
                memory.allocate(y, S::default())?,
                memory.allocate(cb, S::default())?,
                memory.allocate(cr, S::default())?,
            ]))
        }
        if size == 1 {
            zeroed::<u8>(memory, lengths)
        } else {
            zeroed::<u16>(memory, lengths)
        }
    }

    pub(super) fn lengths(&self) -> [usize; 3] {
        with_buffers!(self, planes => planes.each_ref().map(Vec::len))
    }

    pub(super) fn sample_size(&self) -> usize {
        with_samples!(self, S => core::mem::size_of::<S>())
    }

    /// The bytes allocated for the samples.
    pub(super) fn bytes(&self) -> Result<usize> {
        let samples = with_buffers!(self, planes => planes.each_ref().map(Vec::capacity));
        bytes(samples, self.sample_size())
    }

    pub(super) fn views(&self) -> PlaneViews<'_> {
        match self {
            Self::Bytes(planes) => Storage::Bytes(planes.each_ref().map(Vec::as_slice)),
            Self::Words(planes) => Storage::Words(planes.each_ref().map(Vec::as_slice)),
        }
    }
}

impl ReferencePlanes {
    pub(super) fn lengths(&self) -> [usize; 3] {
        with_buffers!(self, planes => planes.each_ref().map(|plane| plane.len()))
    }

    pub(super) fn sample_size(&self) -> usize {
        with_samples!(self, S => core::mem::size_of::<S>())
    }

    /// The bytes allocated for the samples.
    pub(super) fn bytes(&self) -> Result<usize> {
        bytes(self.lengths(), self.sample_size())
    }

    pub(super) fn views(&self) -> PlaneViews<'_> {
        match self {
            Self::Bytes(planes) => Storage::Bytes(planes.each_ref().map(|plane| &**plane)),
            Self::Words(planes) => Storage::Words(planes.each_ref().map(|plane| &**plane)),
        }
    }

    /// Takes finished samples, all of them checked.
    pub(super) fn checked(planes: Planes, depth: BitDepth) -> Result<Self> {
        fn check<S: Stored>(planes: [Vec<S>; 3], depth: BitDepth) -> Result<ReferencePlanes> {
            let [y, cb, cr] = planes.map(|plane| ReferencePlane::checked(plane, depth));
            Ok(S::store([y?, cb?, cr?]))
        }
        with_buffers!(planes, planes => check(planes, depth))
    }

    /// Takes samples that have not been checked.
    pub(super) fn unchecked(planes: Planes, depth: BitDepth) -> Self {
        fn wrap<S: Stored>(planes: [Vec<S>; 3], depth: BitDepth) -> ReferencePlanes {
            S::store(planes.map(|plane| ReferencePlane::unchecked(plane, depth)))
        }
        with_buffers!(planes, planes => wrap(planes, depth))
    }

    pub(super) fn share(&self) -> Option<[Arc<Vec<u8>>; 3]> {
        match self {
            Self::Bytes(planes) => Some(planes.each_ref().map(ReferencePlane::share)),
            Self::Words(_) => None,
        }
    }

    pub(super) fn is_unshared(&mut self) -> bool {
        with_buffers!(self, planes => planes.iter_mut().all(ReferencePlane::is_unshared))
    }

    pub(super) fn into_samples(self) -> Planes {
        match self {
            Self::Bytes(planes) => Storage::Bytes(planes.map(ReferencePlane::into_samples)),
            Self::Words(planes) => Storage::Words(planes.map(ReferencePlane::into_samples)),
        }
    }
}

fn bytes(samples: [usize; 3], size: usize) -> Result<usize> {
    samples
        .iter()
        .try_fold(0usize, |total, &samples| total.checked_add(samples))
        .and_then(|samples| samples.checked_mul(size))
        .ok_or(Error::Limit("reconstruction_memory"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_counts_every_byte_of_its_samples() -> Result<()> {
        for (depth, expected) in [(8, 384), (10, 768)] {
            let size = sample_size(depth);
            let depth = BitDepth::new(depth as u8)?;
            let mut memory = Memory::new(0, expected)?;
            let planes = Planes::allocate(&mut memory, [256, 64, 64], size)?;
            assert_eq!(planes.bytes()?, expected);
            assert_eq!(ReferencePlanes::checked(planes, depth)?.bytes()?, expected);
            let mut memory = Memory::new(0, expected - 1)?;
            assert!(Planes::allocate(&mut memory, [256, 64, 64], size).is_err());
        }
        Ok(())
    }

    impl Clone for Planes {
        fn clone(&self) -> Self {
            match self {
                Self::Bytes(planes) => Self::Bytes(planes.clone()),
                Self::Words(planes) => Self::Words(planes.clone()),
            }
        }
    }

    impl core::fmt::Debug for Planes {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            with_buffers!(self, planes => planes.fmt(f))
        }
    }

    impl core::fmt::Debug for ReferencePlanes {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            with_buffers!(self, planes => planes.fmt(f))
        }
    }

    impl PartialEq for Planes {
        fn eq(&self, other: &Self) -> bool {
            match (self, other) {
                (Self::Bytes(a), Self::Bytes(b)) => a == b,
                (Self::Words(a), Self::Words(b)) => a == b,
                _ => false,
            }
        }
    }

    impl PartialEq for ReferencePlanes {
        fn eq(&self, other: &Self) -> bool {
            match (self, other) {
                (Self::Bytes(a), Self::Bytes(b)) => a == b,
                (Self::Words(a), Self::Words(b)) => a == b,
                _ => false,
            }
        }
    }

    impl PartialEq<Planes> for ReferencePlanes {
        fn eq(&self, other: &Planes) -> bool {
            match (self, other) {
                (Self::Bytes(a), Planes::Bytes(b)) => a == b,
                (Self::Words(a), Planes::Words(b)) => a == b,
                _ => false,
            }
        }
    }

    type Words = [Vec<u16>; 3];

    /// Sample values of a picture, stored back in the type of the picture when dropped.
    pub(crate) struct Edit<'a> {
        words: Words,
        store: Box<dyn FnMut(&Words) + 'a>,
    }

    impl core::ops::Deref for Edit<'_> {
        type Target = Words;

        fn deref(&self) -> &Self::Target {
            &self.words
        }
    }

    impl core::ops::DerefMut for Edit<'_> {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.words
        }
    }

    impl Drop for Edit<'_> {
        fn drop(&mut self) {
            if !std::thread::panicking() {
                (self.store)(&self.words);
            }
        }
    }

    fn put<S: Sample>(samples: &mut [S], words: &[u16]) {
        for (sample, &word) in samples.iter_mut().zip(words) {
            *sample = S::narrow(word);
            assert_eq!(
                sample.widen(),
                word,
                "the sample type cannot hold the value"
            );
        }
    }

    impl Planes {
        pub(crate) fn words(&self) -> Words {
            self.views().words()
        }

        pub(crate) fn edit(&mut self) -> Edit<'_> {
            Edit {
                words: self.words(),
                store: Box::new(|words| {
                    with_buffers!(&mut *self, planes => {
                        for (plane, words) in planes.iter_mut().zip(words) {
                            plane.resize(words.len(), Default::default());
                            put(plane, words);
                        }
                    });
                }),
            }
        }

        pub(crate) fn addresses(&self) -> [usize; 3] {
            with_buffers!(self, planes => planes.each_ref().map(|plane| plane.as_ptr() as usize))
        }

        /// Fills the picture with the largest value of its type.
        pub(crate) fn poison(&mut self) {
            with_buffers!(self, planes => for plane in planes {
                plane.fill(Sample::narrow(u16::MAX));
            });
        }
    }

    impl ReferencePlanes {
        pub(crate) fn words(&self) -> Words {
            self.views().words()
        }

        pub(crate) fn edit(&mut self) -> Edit<'_> {
            Edit {
                words: self.words(),
                store: Box::new(|words| {
                    with_buffers!(&mut *self, planes => {
                        for (plane, words) in planes.iter_mut().zip(words) {
                            assert_eq!(plane.len(), words.len());
                            put(plane.samples_mut(), words);
                        }
                    });
                }),
            }
        }

        pub(crate) fn addresses(&self) -> [usize; 3] {
            with_buffers!(self, planes => planes.each_ref().map(|plane| plane.as_ptr() as usize))
        }

        pub(crate) fn to_planes(&self) -> Planes {
            match self {
                Self::Bytes(planes) => Planes::Bytes(planes.each_ref().map(|plane| plane.to_vec())),
                Self::Words(planes) => Planes::Words(planes.each_ref().map(|plane| plane.to_vec())),
            }
        }
    }

    impl PlaneViews<'_> {
        pub(crate) fn words(&self) -> Words {
            with_buffers!(self, planes => planes.map(|plane| {
                plane.iter().map(|&sample| Sample::widen(sample)).collect()
            }))
        }
    }

    #[test]
    fn samples_of_the_other_type_are_refused() -> Result<()> {
        for depth in [8, 10] {
            let mut planes: Planes = match depth {
                8 => u8::store([vec![1], vec![2], vec![3]]),
                _ => u16::store([vec![1], vec![2], vec![3]]),
            };
            assert_eq!(planes.words(), [[1], [2], [3]]);
            assert_eq!(planes.sample_size(), sample_size(depth));
            assert_eq!(u8::get(&planes).is_ok(), depth == 8);
            assert_eq!(u16::get(&planes).is_ok(), depth == 10);
            assert_eq!(u8::get_mut(&mut planes).is_ok(), depth == 8);
            assert_eq!(u16::get_mut(&mut planes).is_ok(), depth == 10);
        }
        Ok(())
    }
}
