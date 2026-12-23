//! The 2D inverse transform process (section 7.13.3) and the add of its
//! output to the prediction, for 8 and 10 bits.
//!
//! The transforms of the columns, and at 8 bits those of the rows, are in
//! 16-bit elements: the clamping range of both is 16 bits, so the clamps of
//! `H` are saturating additions, and section 7.13.2 requires every other
//! value stored in `T` to fit. At 10 bits the rows have 18 bits and are in
//! 32-bit elements. A stream that breaks that requirement, whose output the
//! specification does not define, can get other samples than from the scalar
//! kernel.

use core::arch::x86_64::*;

use super::{Avx2, load, load_half, load_row, store, store_row};
use crate::tables::{SINPI_1_9, SINPI_2_9, SINPI_3_9, SINPI_4_9};
use crate::transform::{Kind, brev, butterfly_networks, cos128, sin128};
use crate::{BitDepth, Pixel, PlaneMut};

/// The elements of a [`Words`] vector and of a [`Longs`] vector.
const WORDS: usize = 16;
const LONGS: usize = 8;

/// The transform of the columns and whether it is flipped, then the same
/// for the rows.
type Parts = (Kind, bool, Kind, bool);

impl Avx2 {
    /// [`crate::inverse_transform_add`] of a block the caller checked that
    /// is not lossless, or `None`, with nothing written, at 12 bits.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn inverse_transform_add<P: Pixel>(
        self,
        plane: &mut PlaneMut<'_, P>,
        at: (usize, usize),
        (log2w, log2h): (u32, u32),
        parts: Parts,
        row_shift: u32,
        dequant: &[i32],
        bit_depth: BitDepth,
    ) -> Option<()> {
        if bit_depth == BitDepth::Twelve {
            return None;
        }
        let block = Block {
            log2w,
            log2h,
            parts,
            row_shift,
            wide: bit_depth != BitDepth::Eight,
        };
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe {
            if log2w <= 4 && log2h <= 4 {
                transform_add::<P, { 16 * 16 }>(plane, at, &block, dequant, bit_depth);
            } else {
                transform_add::<P, { 64 * 64 }>(plane, at, &block, dequant, bit_depth);
            }
        }
        Some(())
    }
}

struct Block {
    log2w: u32,
    log2h: u32,
    parts: Parts,
    row_shift: u32,
    /// Whether the rows need more than 16 bits.
    wide: bool,
}

/// A vector of pairs of the 16-bit values `a` and `b`.
#[inline]
#[target_feature(enable = "avx2")]
fn pair(a: i64, b: i64) -> __m256i {
    _mm256_set1_epi32((a as i32 & 0xffff) | (b as i32) << 16)
}

/// `Round2( v, 12 )` of 32-bit elements.
#[inline]
#[target_feature(enable = "avx2")]
fn round12(v: __m256i) -> __m256i {
    _mm256_srai_epi32::<12>(_mm256_add_epi32(v, _mm256_set1_epi32(1 << 11)))
}

/// The factor, over 4096, of the identity transform of 2 to the `n` points
/// (section 7.13.2.15).
fn identity_factor(n: u32) -> i64 {
    match n {
        2 => 5793,
        3 => 2 << 12,
        4 => 11586,
        _ => 4 << 12,
    }
}

/// The array `T` of `N` point transforms of 16 rows or columns at once, in
/// 16-bit elements.
struct Words<const N: usize> {
    t: [__m256i; N],
}

impl<const N: usize> Words<N> {
    butterfly_networks!(
        #[inline]
        #[target_feature(enable = "avx2")]
    );

    #[inline]
    #[target_feature(enable = "avx2")]
    fn zero(&self) -> __m256i {
        _mm256_setzero_si256()
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn minus(&self, v: __m256i) -> __m256i {
        _mm256_subs_epi16(_mm256_setzero_si256(), v)
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn get(&self, i: usize) -> __m256i {
        self.t.get(i).copied().unwrap_or(_mm256_setzero_si256())
    }

    #[inline]
    fn set(&mut self, i: usize, v: __m256i) {
        if let Some(t) = self.t.get_mut(i) {
            *t = v;
        }
    }

    /// `Round2( a * f[ 0 ] + b * f[ 1 ], 12 )` for each `f` of `factors`,
    /// from the interleaved `a` and `b`.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn sums(a: __m256i, b: __m256i, factors: __m256i) -> __m256i {
        let low = _mm256_madd_epi16(_mm256_unpacklo_epi16(a, b), factors);
        let high = _mm256_madd_epi16(_mm256_unpackhi_epi16(a, b), factors);
        _mm256_packs_epi32(round12(low), round12(high))
    }

    /// `B( a, b, angle, flip )`.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn b(&mut self, a: usize, b: usize, angle: i32, flip: bool) {
        let (ta, tb) = (self.get(a), self.get(b));
        let (cos, sin) = (cos128(angle), sin128(angle));
        let x = Self::sums(ta, tb, pair(cos, -sin));
        let y = Self::sums(ta, tb, pair(sin, cos));
        let (x, y) = if flip { (y, x) } else { (x, y) };
        self.set(a, x);
        self.set(b, y);
    }

    /// `H( a, b, flip, 16 )`.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn h(&mut self, a: usize, b: usize, flip: bool, _: u32) {
        let (a, b) = if flip { (b, a) } else { (a, b) };
        let (x, y) = (self.get(a), self.get(b));
        self.set(a, _mm256_adds_epi16(x, y));
        self.set(b, _mm256_subs_epi16(x, y));
    }

    /// The inverse ADST4 process (section 7.13.2.6), its sums gathered by
    /// input.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn adst4(&mut self) {
        let [s1, s2, s3, s4] = [SINPI_1_9, SINPI_2_9, SINPI_3_9, SINPI_4_9].map(i64::from);
        let (t0, t1, t2, t3) = (self.get(0), self.get(1), self.get(2), self.get(3));
        let (even_low, even_high) = (_mm256_unpacklo_epi16(t0, t2), _mm256_unpackhi_epi16(t0, t2));
        let (odd_low, odd_high) = (_mm256_unpacklo_epi16(t3, t1), _mm256_unpackhi_epi16(t3, t1));
        let outputs = [
            (pair(s1, s4), pair(s2, s3)),
            (pair(s2, -s1), pair(-s4, s3)),
            (pair(s3, -s3), pair(s3, 0)),
            (pair(s1 + s2, s4 - s1), pair(s2 - s4, -s3)),
        ];
        for (i, (even, odd)) in outputs.into_iter().enumerate() {
            let sum = |e, o| {
                let sum = _mm256_add_epi32(_mm256_madd_epi16(e, even), _mm256_madd_epi16(o, odd));
                round12(sum)
            };
            let v = _mm256_packs_epi32(sum(even_low, odd_low), sum(even_high, odd_high));
            self.set(i, v);
        }
    }

    /// The transform `kind`, then `Round2( T[ i ], shift )` clamped to 16
    /// bits.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn transform(&mut self, kind: Kind, shift: u32) {
        let n = N.ilog2();
        match (kind, n) {
            (Kind::Dct, _) => self.dct(n, 16),
            (Kind::Adst, 2) => self.adst4(),
            (Kind::Adst, 3) => self.adst8(16),
            (Kind::Adst, _) => self.adst16(16),
            (Kind::Identity, _) => {
                // The scaled values can need 17 bits before the shift.
                let factors = pair(identity_factor(n), 1 << 11);
                let round = _mm256_set1_epi32((1 << shift) >> 1);
                let shift = _mm_cvtsi32_si128(shift as i32);
                let one = _mm256_set1_epi16(1);
                for t in &mut self.t {
                    let scaled = |t| {
                        let v = _mm256_srai_epi32::<12>(_mm256_madd_epi16(t, factors));
                        _mm256_sra_epi32(_mm256_add_epi32(v, round), shift)
                    };
                    *t = _mm256_packs_epi32(
                        scaled(_mm256_unpacklo_epi16(*t, one)),
                        scaled(_mm256_unpackhi_epi16(*t, one)),
                    );
                }
                return;
            }
        }
        if shift > 0 {
            // Round2( v, shift ) as ( v * 2^( 15 - shift ) + 2^14 ) >> 15.
            let factor = _mm256_set1_epi16(1 << (15 - shift));
            for t in &mut self.t {
                *t = _mm256_mulhrs_epi16(*t, factor);
            }
        }
    }
}

/// The array `T` of `N` point transforms of 8 rows at once, in 32-bit
/// elements.
struct Longs<const N: usize> {
    t: [__m256i; N],
    /// The clamping range of `H`.
    min: __m256i,
    max: __m256i,
}

impl<const N: usize> Longs<N> {
    butterfly_networks!(
        #[inline]
        #[target_feature(enable = "avx2")]
    );

    #[inline]
    #[target_feature(enable = "avx2")]
    fn zero(&self) -> __m256i {
        _mm256_setzero_si256()
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn minus(&self, v: __m256i) -> __m256i {
        _mm256_sub_epi32(_mm256_setzero_si256(), v)
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn get(&self, i: usize) -> __m256i {
        self.t.get(i).copied().unwrap_or(_mm256_setzero_si256())
    }

    #[inline]
    fn set(&mut self, i: usize, v: __m256i) {
        if let Some(t) = self.t.get_mut(i) {
            *t = v;
        }
    }

    /// `v * factor`.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn times(v: __m256i, factor: i64) -> __m256i {
        _mm256_mullo_epi32(v, _mm256_set1_epi32(factor as i32))
    }

    /// `B( a, b, angle, flip )`.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn b(&mut self, a: usize, b: usize, angle: i32, flip: bool) {
        let (ta, tb) = (self.get(a), self.get(b));
        let (cos, sin) = (cos128(angle), sin128(angle));
        let x = _mm256_sub_epi32(Self::times(ta, cos), Self::times(tb, sin));
        let y = _mm256_add_epi32(Self::times(ta, sin), Self::times(tb, cos));
        let (x, y) = if flip { (y, x) } else { (x, y) };
        self.set(a, round12(x));
        self.set(b, round12(y));
    }

    /// `H( a, b, flip, r )` for the range the values were made with.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn h(&mut self, a: usize, b: usize, flip: bool, _: u32) {
        let (a, b) = if flip { (b, a) } else { (a, b) };
        let (x, y) = (self.get(a), self.get(b));
        let (min, max) = (self.min, self.max);
        let clamp = |v| _mm256_min_epi32(_mm256_max_epi32(v, min), max);
        self.set(a, clamp(_mm256_add_epi32(x, y)));
        self.set(b, clamp(_mm256_sub_epi32(x, y)));
    }

    /// The inverse ADST4 process (section 7.13.2.6), its sums gathered by
    /// input.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn adst4(&mut self) {
        let [s1, s2, s3, s4] = [SINPI_1_9, SINPI_2_9, SINPI_3_9, SINPI_4_9].map(i64::from);
        let inputs = [self.get(0), self.get(1), self.get(2), self.get(3)];
        let outputs = [
            [s1, s3, s4, s2],
            [s2, s3, -s1, -s4],
            [s3, 0, -s3, s3],
            [s1 + s2, -s3, s4 - s1, s2 - s4],
        ];
        for (i, factors) in outputs.into_iter().enumerate() {
            let mut sum = _mm256_setzero_si256();
            for (&t, factor) in inputs.iter().zip(factors) {
                sum = _mm256_add_epi32(sum, Self::times(t, factor));
            }
            self.set(i, round12(sum));
        }
    }

    /// The transform `kind`, then `Round2( T[ i ], shift )`.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn transform(&mut self, kind: Kind, shift: u32) {
        let n = N.ilog2();
        match (kind, n) {
            (Kind::Dct, _) => self.dct(n, 0),
            (Kind::Adst, 2) => self.adst4(),
            (Kind::Adst, 3) => self.adst8(0),
            (Kind::Adst, _) => self.adst16(0),
            (Kind::Identity, _) => {
                for t in &mut self.t {
                    *t = round12(Self::times(*t, identity_factor(n)));
                }
            }
        }
        let round = _mm256_set1_epi32((1 << shift) >> 1);
        let shift = _mm_cvtsi32_si128(shift as i32);
        for t in &mut self.t {
            *t = _mm256_sra_epi32(_mm256_add_epi32(*t, round), shift);
        }
    }
}

/// The transpose of 16 by 16 16-bit elements.
#[inline]
#[target_feature(enable = "avx2")]
fn transpose16(rows: &[__m256i; 16]) -> [__m256i; 16] {
    let a = interleave(rows, |x, y| {
        [_mm256_unpacklo_epi16(x, y), _mm256_unpackhi_epi16(x, y)]
    });
    let b = interleave(&a, |x, y| {
        [_mm256_unpacklo_epi16(x, y), _mm256_unpackhi_epi16(x, y)]
    });
    let c = interleave(&b, |x, y| {
        [_mm256_unpacklo_epi16(x, y), _mm256_unpackhi_epi16(x, y)]
    });
    interleave(&c, |x, y| {
        [_mm256_unpacklo_epi16(x, y), _mm256_unpackhi_epi16(x, y)]
    })
}
