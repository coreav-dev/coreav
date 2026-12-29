//! Pixel kernels of CoreAV's AV1 decoder: the inverse transforms with the
//! add of their output to the prediction, the intra predictors, chroma
//! from luma and palettes included, block inter prediction with the masks
//! and blends of compound and inter-intra prediction, the in-loop filters
//! (deblocking, CDEF and loop restoration), superres upscaling and film
//! grain synthesis.
//!
//! The kernels are pure arithmetic over samples. They hold no decoder state
//! and read no bitstream. Each works in a plane view ([`PlaneMut`]) at a
//! position the decoder gives, and returns `None`, writing nothing, when a
//! sample it would read or write lies outside the view. Their other inputs
//! are typed to the domains the specification gives them ([`BitDepth`],
//! [`TxSize`], [`TxType`], [`IntraMode`]), and the coefficients are clamped
//! to the range the dequantization process produces, so no
//! coefficient makes the arithmetic overflow.
//!
//! The samples of a plane must not exceed the bit depth, and the predictions
//! a write or blend reads must be in the range [`block_inter_prediction`] and
//! the warps give. Everything these kernels write is, so a decoder's always
//! are. The result for other values is not specified and can depend on the
//! CPU, but no sample outside the view is read or written.
//!
//! The kernels are written from sections 7.11.2 to 7.11.5, 7.13, 7.14.6 to
//! 7.17 and 7.18.3 of the AV1 Bitstream & Decoding Process Specification
//! (version 1.0.0 with Errata 1).
//!
//! ```
//! use coreav_kernels_av1::{BitDepth, PlaneMut, TxSize, TxType, inverse_transform_add};
//!
//! let mut samples = vec![100u8; 4 * 4];
//! let mut plane = PlaneMut::new(&mut samples, 4, 4, 4).expect("the plane holds its rows");
//! let mut dequant = [0i32; 16];
//! dequant[0] = 32;
//! // A 4x4 DCT whose only coefficient is a DC of 32 raises every sample by 1.
//! inverse_transform_add(&mut plane, 0, 0, TxSize::Tx4x4, TxType::DctDct, false, &dequant, BitDepth::Eight)
//!     .expect("the block is inside the plane");
//! assert_eq!(samples, [101u8; 16]);
//! ```

#[forbid(unsafe_code)]
mod cdef;
#[forbid(unsafe_code)]
mod compound;
#[forbid(unsafe_code)]
mod deblock;
#[forbid(unsafe_code)]
mod grain;
#[forbid(unsafe_code)]
mod inter;
#[forbid(unsafe_code)]
mod intra;
#[forbid(unsafe_code)]
mod palette;
#[forbid(unsafe_code)]
mod restoration;
#[allow(unsafe_code)]
mod rows;
#[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
#[allow(unsafe_code)]
mod simd;
#[forbid(unsafe_code)]
mod superres;
#[forbid(unsafe_code)]
mod tables;
#[forbid(unsafe_code)]
mod transform;
#[forbid(unsafe_code)]
mod warp;

pub use cdef::{CdefStrength, cdef_direction, cdef_filter};
pub use compound::{
    Blend, COMPOUND_BIAS, InterIntraMode, Mask, difference_weight_mask, distance_weights,
    inter_intra_mask, inter_post_round, wedge_mask, write_compound, write_inter_intra,
};
pub use deblock::{FilterSize, Pass, Strength, loop_filter_edge};
pub use grain::{FilmGrain, GrainFrame, film_grain, film_grain_bytes};
pub use inter::{InterBlock, InterpFilter, block_inter_prediction, write_prediction};
pub use intra::{Cfl, Intra, IntraMode, predict_cfl, predict_intra};
pub use palette::predict_palette;
pub use restoration::{Block as RestorationBlock, Source, self_guided_filter, wiener_filter};
pub use rows::{SampleWriter, SharedSamples};
pub use superres::{Upscale, superres_upscale};
#[cfg(feature = "conformance")]
pub use transform::conformance_broken;
pub use transform::{TxSize, TxType, inverse_transform_add};
pub use warp::{
    Shear, WarpBlock, block_warp, obmc_mask, overlap_blend, setup_shear, warp_estimation,
};

/// Runs `f` with the scalar kernels on this thread, for tests that compare
/// the two.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn without_simd<T>(f: impl FnOnce() -> T) -> T {
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    return simd::disabled(f);
    #[cfg(not(all(target_arch = "x86_64", not(feature = "scalar"))))]
    f()
}

/// `BitDepth`: 8, 10 or 12 bits per sample (section 6.4.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitDepth {
    /// 8 bits.
    Eight,
    /// 10 bits.
    Ten,
    /// 12 bits.
    Twelve,
}

impl BitDepth {
    /// The depth of `bits` bits, or `None` unless it is 8, 10 or 12.
    pub fn from_bits(bits: u8) -> Option<Self> {
        Some(match bits {
            8 => BitDepth::Eight,
            10 => BitDepth::Ten,
            12 => BitDepth::Twelve,
            _ => return None,
        })
    }

    /// Its number of bits.
    pub fn bits(self) -> u32 {
        match self {
            BitDepth::Eight => 8,
            BitDepth::Ten => 10,
            BitDepth::Twelve => 12,
        }
    }

    /// The largest sample, `(1 << BitDepth) - 1`.
    fn max(self) -> i64 {
        (1 << self.bits()) - 1
    }
}

/// The most bytes a kernel allocates while it runs, other than
/// [`film_grain`]: [`block_inter_prediction`] of 128x128 samples from a
/// reference twice as high, or [`self_guided_filter`] of 64x64.
pub const WORKING_BYTES: usize = 136 << 10;

mod sealed {
    /// A slice of samples by their type.
    pub enum Samples<'a> {
        Eight(&'a [u8]),
        High(&'a [u16]),
    }

    /// As [`Samples`], to write.
    pub enum SamplesMut<'a> {
        Eight(&'a mut [u8]),
        High(&'a mut [u16]),
    }

    pub trait Sealed: Sized {
        fn samples(s: &[Self]) -> Samples<'_>;
        fn samples_mut(s: &mut [Self]) -> SamplesMut<'_>;
    }

    impl Sealed for u8 {
        fn samples(s: &[Self]) -> Samples<'_> {
            Samples::Eight(s)
        }
        fn samples_mut(s: &mut [Self]) -> SamplesMut<'_> {
            SamplesMut::Eight(s)
        }
    }

    impl Sealed for u16 {
        fn samples(s: &[Self]) -> Samples<'_> {
            Samples::High(s)
        }
        fn samples_mut(s: &mut [Self]) -> SamplesMut<'_> {
            SamplesMut::High(s)
        }
    }
}

/// A sample: `u8` for 8-bit video, `u16` for 10 and 12 bits.
///
/// The trait is sealed: the kernels' arithmetic is bounded for samples of
/// these two types, so no other type can be one.
pub trait Pixel: sealed::Sealed + Copy + Default + core::fmt::Debug + PartialEq + 'static {
    /// The sample's value.
    fn get(self) -> i64;
    /// `Clip1( v )` at `bit_depth`: `v` clamped to 0 and
    /// `(1 << BitDepth) - 1`, and to the type's range.
    fn clip(v: i64, bit_depth: BitDepth) -> Self;
}

impl Pixel for u8 {
    fn get(self) -> i64 {
        i64::from(self)
    }

    fn clip(v: i64, _bit_depth: BitDepth) -> Self {
        v.clamp(0, 255) as u8
    }
}

impl Pixel for u16 {
    fn get(self) -> i64 {
        i64::from(self)
    }

    fn clip(v: i64, bit_depth: BitDepth) -> Self {
        v.clamp(0, bit_depth.max()) as u16
    }
}

/// A plane of samples, `width` by `height`, whose rows are `stride`
/// samples apart: the part of `CurrFrame[ plane ]` the decoder allocated.
#[derive(Debug)]
pub struct PlaneMut<'a, P> {
    data: &'a mut [P],
    stride: usize,
    width: usize,
    height: usize,
}

impl<'a, P: Pixel> PlaneMut<'a, P> {
    /// The plane of `width` by `height` samples in `data`, or `None` when
    /// `data` does not hold `height` rows of `stride` samples or a row is
    /// wider than `stride`.
    pub fn new(data: &'a mut [P], stride: usize, width: usize, height: usize) -> Option<Self> {
        if width > stride || stride.checked_mul(height)? > data.len() {
            return None;
        }
        Some(PlaneMut {
            data,
            stride,
            width,
            height,
        })
    }

    /// A view that reads the same samples.
    pub fn as_plane(&self) -> Plane<'_, P> {
        Plane {
            data: self.data,
            stride: self.stride,
            width: self.width,
            height: self.height,
        }
    }

    /// Whether the `w` by `h` samples at `(x, y)` are all inside.
    fn holds(&self, x: usize, y: usize, w: usize, h: usize) -> bool {
        x.checked_add(w).is_some_and(|e| e <= self.width)
            && y.checked_add(h).is_some_and(|e| e <= self.height)
    }

    /// The sample at `(x, y)`, which the caller checked is inside.
    fn at(&self, x: usize, y: usize) -> i64 {
        self.data.get(y * self.stride + x).map_or(0, |p| p.get())
    }

    /// Sets the sample at `(x, y)`, which the caller checked is inside.
    fn put(&mut self, x: usize, y: usize, v: P) {
        if let Some(p) = self.data.get_mut(y * self.stride + x) {
            *p = v;
        }
    }

    /// The `w` samples of row `y` from column `x`; the caller checked them
    /// with [`PlaneMut::holds`].
    fn row_mut(&mut self, x: usize, y: usize, w: usize) -> &mut [P] {
        let start = y * self.stride + x;
        self.data.get_mut(start..start + w).unwrap_or_default()
    }
}

/// A plane to read, as [`PlaneMut`] describes it.
#[derive(Clone, Copy, Debug)]
pub struct Plane<'a, P> {
    data: &'a [P],
    stride: usize,
    width: usize,
    height: usize,
}

impl<'a, P: Pixel> Plane<'a, P> {
    /// The plane of `width` by `height` samples in `data`, as
    /// [`PlaneMut::new`].
    pub fn new(data: &'a [P], stride: usize, width: usize, height: usize) -> Option<Self> {
        if width > stride || stride.checked_mul(height)? > data.len() {
            return None;
        }
        Some(Plane {
            data,
            stride,
            width,
            height,
        })
    }

    /// The sample at `(x, y)`, which the caller checked is inside.
    fn at(&self, x: usize, y: usize) -> i64 {
        self.data.get(y * self.stride + x).map_or(0, |p| p.get())
    }

    fn holds(&self, x: usize, y: usize, w: usize, h: usize) -> bool {
        x.checked_add(w).is_some_and(|e| e <= self.width)
            && y.checked_add(h).is_some_and(|e| e <= self.height)
    }
}

/// Whether `len` samples hold `h` rows of `w` samples whose starts are
/// `stride` apart.
fn holds_rows(len: usize, w: usize, h: usize, stride: usize) -> bool {
    h == 0
        || (h - 1)
            .checked_mul(stride)
            .and_then(|start| start.checked_add(w))
            .is_some_and(|end| end <= len)
}

/// `Round2( x, n )` (section 4.7).
fn round2(x: i64, n: u32) -> i64 {
    if n == 0 { x } else { (x + (1 << (n - 1))) >> n }
}

/// `Round2Signed( x, n )` (section 4.7).
fn round2_signed(x: i64, n: u32) -> i64 {
    if x >= 0 { round2(x, n) } else { -round2(-x, n) }
}

/// `Clip1( x )` (section 4.7) at `bit_depth`.
fn clip1(x: i64, bit_depth: BitDepth) -> i64 {
    x.clamp(0, bit_depth.max())
}

/// `hash` continued over `samples` (FNV-1a over 16-bit values), which tests
/// compare with a known one.
#[cfg(test)]
fn hash_samples<'a>(hash: u64, samples: impl IntoIterator<Item = &'a u16>) -> u64 {
    let start = hash ^ 0xcbf2_9ce4_8422_2325;
    samples.into_iter().fold(start, |hash, &v| {
        (hash ^ u64::from(v)).wrapping_mul(0x100_0000_01b3)
    })
}
