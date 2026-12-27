//! AVX2 kernels, each bit-identical to the scalar kernel it stands for on
//! the inputs a decoder makes: samples no larger than the bit depth allows,
//! and predictions made by this crate's predictors.
//!
//! The kernels read and write memory only through the functions of this
//! file, which take slices and check that the vector lies inside.

use core::arch::x86_64::*;

use crate::Pixel;
use crate::sealed::{Samples, SamplesMut};

mod blend;
mod cdef;
mod cfl;
mod deblock;
mod grain;
mod inter;
mod intra;
mod restoration;
#[cfg(test)]
mod tests;
mod transform;
mod warp;

/// Proof that the CPU has AVX2: only [`Avx2::detect`] makes one.
#[derive(Clone, Copy)]
pub(crate) struct Avx2(());

impl Avx2 {
    pub(crate) fn detect() -> Option<Self> {
        #[cfg(any(test, feature = "test-support"))]
        if DISABLED.get() {
            return None;
        }
        std::is_x86_feature_detected!("avx2").then_some(Avx2(()))
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static DISABLED: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// [`crate::without_simd`].
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn disabled<T>(f: impl FnOnce() -> T) -> T {
    let before = DISABLED.replace(true);
    let result = f();
    DISABLED.set(before);
    result
}

/// Integers, of which any bytes are a value and which have no padding.
trait Word: Copy {}
impl Word for i8 {}
impl Word for u8 {}
impl Word for i16 {}
impl Word for u16 {}
impl Word for i32 {}

/// The `BYTES` bytes of `s` from element `at`, or `None` when they are not
/// all inside.
#[inline(always)]
fn bytes_at<T: Word, const BYTES: usize>(s: &[T], at: usize) -> Option<*const T> {
    let inside = s.get(at..)?.get(..BYTES / size_of::<T>())?;
    Some(inside.as_ptr())
}

/// As [`bytes_at`], to write.
#[inline(always)]
fn bytes_at_mut<T: Word, const BYTES: usize>(s: &mut [T], at: usize) -> Option<*mut T> {
    let inside = s.get_mut(at..)?.get_mut(..BYTES / size_of::<T>())?;
    Some(inside.as_mut_ptr())
}

/// The 32 bytes of `s` from element `at`; zeros when they are not all
/// inside.
#[inline]
#[target_feature(enable = "avx2")]
fn load<T: Word>(s: &[T], at: usize) -> __m256i {
    match bytes_at::<T, 32>(s, at) {
        // SAFETY: the pointer is to 32 initialized bytes of `s`, and the load
        // needs no alignment.
        Some(p) => unsafe { _mm256_loadu_si256(p.cast()) },
        None => _mm256_setzero_si256(),
    }
}

/// The 16 bytes of `s` from element `at`; zeros when they are not all
/// inside.
#[inline]
#[target_feature(enable = "avx2")]
fn load_half<T: Word>(s: &[T], at: usize) -> __m128i {
    match bytes_at::<T, 16>(s, at) {
        // SAFETY: the pointer is to 16 initialized bytes of `s`, and the load
        // needs no alignment.
        Some(p) => unsafe { _mm_loadu_si128(p.cast()) },
        None => _mm_setzero_si128(),
    }
}

/// Stores `v` in the 32 bytes of `s` from element `at`; nothing when they
/// are not all inside.
#[inline]
#[target_feature(enable = "avx2")]
fn store<T: Word>(s: &mut [T], at: usize, v: __m256i) {
    if let Some(p) = bytes_at_mut::<T, 32>(s, at) {
        // SAFETY: the pointer is to 32 bytes of `s`, borrowed mutably, and
        // the store needs no alignment.
        unsafe { _mm256_storeu_si256(p.cast(), v) }
    }
}

/// Stores `v` in the 16 bytes of `s` from element `at`; nothing when they
/// are not all inside.
#[inline]
#[target_feature(enable = "avx2")]
fn store_half<T: Word>(s: &mut [T], at: usize, v: __m128i) {
    if let Some(p) = bytes_at_mut::<T, 16>(s, at) {
        // SAFETY: the pointer is to 16 bytes of `s`, borrowed mutably, and
        // the store needs no alignment.
        unsafe { _mm_storeu_si128(p.cast(), v) }
    }
}

/// The 8 bytes of `s` from element `at` in the low half; zeros when they are
/// not all inside.
#[inline]
#[target_feature(enable = "avx2")]
fn load_quarter<T: Word>(s: &[T], at: usize) -> __m128i {
    match bytes_at::<T, 8>(s, at) {
        // SAFETY: the pointer is to 8 initialized bytes of `s`, and the load
        // needs no alignment.
        Some(p) => unsafe { _mm_loadl_epi64(p.cast()) },
        None => _mm_setzero_si128(),
    }
}

/// Stores the low 8 bytes of `v` in `s` from element `at`; nothing when they
/// are not all inside.
#[inline]
#[target_feature(enable = "avx2")]
fn store_quarter<T: Word>(s: &mut [T], at: usize, v: __m128i) {
    if let Some(p) = bytes_at_mut::<T, 8>(s, at) {
        // SAFETY: the pointer is to 8 bytes of `s`, borrowed mutably, and
        // the store needs no alignment.
        unsafe { _mm_storel_epi64(p.cast(), v) }
    }
}

/// The 4 samples of `s` from `at`, each in 16 bits; zeros when they are not
/// all inside.
#[inline]
#[target_feature(enable = "avx2")]
fn load_four<P: Pixel>(s: &[P], at: usize) -> __m128i {
    match P::samples(s) {
        Samples::Eight(s) => {
            let four = s.get(at..).and_then(|s| s.first_chunk());
            let four = i32::from_le_bytes(four.copied().unwrap_or_default());
            _mm_cvtepu8_epi16(_mm_cvtsi32_si128(four))
        }
        Samples::High(s) => load_quarter(s, at),
    }
}

/// Sets the 4 samples of `s` from `at` to the low 4 values of `v`, each 0 to
/// the largest sample; nothing when they are not all inside.
#[inline]
#[target_feature(enable = "avx2")]
fn store_four<P: Pixel>(s: &mut [P], at: usize, v: __m128i) {
    match P::samples_mut(s) {
        SamplesMut::Eight(s) => {
            if let Some(to) = s.get_mut(at..).and_then(|s| s.first_chunk_mut()) {
                *to = _mm_cvtsi128_si32(_mm_packus_epi16(v, v)).to_le_bytes();
            }
        }
        SamplesMut::High(s) => store_quarter(s, at, v),
    }
}

/// The 16 samples of `s` from `at`, each in 16 bits.
#[inline]
#[target_feature(enable = "avx2")]
fn load_samples<P: Pixel>(s: &[P], at: usize) -> __m256i {
    match P::samples(s) {
        Samples::Eight(s) => _mm256_cvtepu8_epi16(load_half(s, at)),
        Samples::High(s) => load(s, at),
    }
}

/// The up to 16 samples of `s`, each in 16 bits, then zeros.
#[inline]
#[target_feature(enable = "avx2")]
fn load_row<P: Pixel>(s: &[P]) -> __m256i {
    match (s.len(), P::samples(s)) {
        (16.., _) => return load_samples(s, 0),
        (8, Samples::Eight(s)) => {
            return _mm256_zextsi128_si256(_mm_cvtepu8_epi16(load_quarter(s, 0)));
        }
        (8, Samples::High(s)) => return _mm256_zextsi128_si256(load_half(s, 0)),
        (4, _) => return _mm256_zextsi128_si256(load_four(s, 0)),
        _ => {}
    }
    let mut row = [P::default(); 16];
    for (to, from) in row.iter_mut().zip(s) {
        *to = *from;
    }
    load_samples(&row, 0)
}

/// Sets the up to 16 samples of `s` to the first of the 16 values `v`, each
/// 0 to the largest sample.
#[inline]
#[target_feature(enable = "avx2")]
fn store_row<P: Pixel>(s: &mut [P], v: __m256i) {
    if s.len() == 4 {
        return store_four(s, 0, _mm256_castsi256_si128(v));
    }
    match P::samples_mut(s) {
        SamplesMut::Eight(s) => {
            let v = _mm256_permute4x64_epi64::<0b1000>(_mm256_packus_epi16(v, v));
            let v = _mm256_castsi256_si128(v);
            match s.len() {
                16.. => store_half(s, 0, v),
                8 => store_quarter(s, 0, v),
                _ => {
                    let mut row = [0; 16];
                    store_half(&mut row, 0, v);
                    copy(s, &row);
                }
            }
        }
        SamplesMut::High(s) => match s.len() {
            16.. => store(s, 0, v),
            8 => store_half(s, 0, _mm256_castsi256_si128(v)),
            _ => {
                let mut row = [0; 16];
                store(&mut row, 0, v);
                copy(s, &row);
            }
        },
    }
}

/// The first `N` elements of rows `stride` apart.
struct Rows<'a, T, const N: usize> {
    rest: &'a [T],
    stride: usize,
}

impl<'a, T, const N: usize> Rows<'a, T, N> {
    /// The rows from element `first` of `data` on.
    #[inline]
    fn new(data: &'a [T], first: usize, stride: usize) -> Self {
        let rest = data.get(first..).unwrap_or_default();
        Rows { rest, stride }
    }
}

impl<'a, T, const N: usize> Iterator for Rows<'a, T, N> {
    type Item = &'a [T; N];

    #[inline]
    fn next(&mut self) -> Option<&'a [T; N]> {
        let row = self.rest.first_chunk()?;
        let (_, rest) = self
            .rest
            .split_at_checked(self.stride.min(self.rest.len()))?;
        self.rest = rest;
        Some(row)
    }
}

/// As [`Rows`], to write.
struct RowsMut<'a, T, const N: usize> {
    rest: &'a mut [T],
    stride: usize,
}

impl<'a, T, const N: usize> RowsMut<'a, T, N> {
    #[inline]
    fn new(data: &'a mut [T], first: usize, stride: usize) -> Self {
        let rest = data.get_mut(first..).unwrap_or_default();
        RowsMut { rest, stride }
    }
}

impl<'a, T, const N: usize> Iterator for RowsMut<'a, T, N> {
    type Item = &'a mut [T; N];

    #[inline]
    fn next(&mut self) -> Option<&'a mut [T; N]> {
        let rest = core::mem::take(&mut self.rest);
        let (row, rest) = rest.split_at_mut_checked(self.stride.min(rest.len()))?;
        self.rest = rest;
        row.first_chunk_mut()
    }
}

/// `Clip1( v )` with `max` the largest sample.
#[inline]
#[target_feature(enable = "avx2")]
fn clip(v: __m256i, max: __m256i) -> __m256i {
    _mm256_min_epi16(_mm256_max_epi16(v, _mm256_setzero_si256()), max)
}

#[inline]
fn copy<T: Copy>(to: &mut [T], from: &[T]) {
    for (to, from) in to.iter_mut().zip(from) {
        *to = *from;
    }
}
