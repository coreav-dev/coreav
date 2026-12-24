//! The 2D inverse transform process (section 7.13.3) and the add of its
//! output to the prediction, for 8 and 10 bits.
//!
//! The transforms of the columns, and at 8 bits those of the rows, are in
//! 16-bit elements: the clamping range of both is 16 bits, so the clamps of
//! `H` are saturating additions. Section 7.13.2 requires every other value
//! stored in `T` to fit; one that does not, for which the specification
//! defines no output, saturates as in the scalar kernel. At 10 bits the rows
//! have 18 bits and are in 32-bit elements, which hold every value.

use core::arch::x86_64::*;

use super::{Avx2, clip, copy, load, load_half, load_row, store, store_half, store_row};
use crate::tables::{SINPI_1_9, SINPI_2_9, SINPI_3_9, SINPI_4_9};
use crate::transform::{
    Kind, adst_input_permutation, adst_output_permutation, brev, butterflies, cos128,
    dct_permutation, sin128,
};
use crate::{BitDepth, Pixel, PlaneMut, round2};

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
    /// The inverse DCT process (section 7.13.2.3).
    #[inline]
    #[target_feature(enable = "avx2")]
    fn dct(&mut self, n: u32, r: u32) {
        butterflies!(dct self, n, r)
    }

    /// The inverse ADST8 process (section 7.13.2.7).
    #[inline]
    #[target_feature(enable = "avx2")]
    fn adst8(&mut self, r: u32) {
        butterflies!(adst8 self, r)
    }

    /// The inverse ADST16 process (section 7.13.2.8).
    #[inline]
    #[target_feature(enable = "avx2")]
    fn adst16(&mut self, r: u32) {
        butterflies!(adst16 self, r)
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
    /// The inverse DCT process (section 7.13.2.3).
    #[inline]
    #[target_feature(enable = "avx2")]
    fn dct(&mut self, n: u32, r: u32) {
        butterflies!(dct self, n, r)
    }

    /// The inverse ADST8 process (section 7.13.2.7).
    #[inline]
    #[target_feature(enable = "avx2")]
    fn adst8(&mut self, r: u32) {
        butterflies!(adst8 self, r)
    }

    /// The inverse ADST16 process (section 7.13.2.8).
    #[inline]
    #[target_feature(enable = "avx2")]
    fn adst16(&mut self, r: u32) {
        butterflies!(adst16 self, r)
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

/// The transposes of the two 8 by 8 blocks of 16-bit elements in the low and
/// the high halves of 8 vectors.
#[inline]
#[target_feature(enable = "avx2")]
pub(super) fn transpose8_halves(mut rows: [__m256i; 8]) -> [__m256i; 8] {
    // Interleaving each row with the one 4 below turns the 6 bits of an
    // element's place, 3 of the row then 3 of the column, by one bit.
    for _ in 0..3 {
        let [a, b, c, d, e, f, g, h] = rows;
        rows = [
            _mm256_unpacklo_epi16(a, e),
            _mm256_unpackhi_epi16(a, e),
            _mm256_unpacklo_epi16(b, f),
            _mm256_unpackhi_epi16(b, f),
            _mm256_unpacklo_epi16(c, g),
            _mm256_unpackhi_epi16(c, g),
            _mm256_unpacklo_epi16(d, h),
            _mm256_unpackhi_epi16(d, h),
        ];
    }
    rows
}

/// The transpose of the 16 by 16 16-bit elements whose first and last 8
/// rows are `top` and `bottom`.
#[inline]
#[target_feature(enable = "avx2")]
pub(super) fn transpose16([top, bottom]: [[__m256i; 8]; 2]) -> [[__m256i; 8]; 2] {
    let (top, bottom) = (transpose8_halves(top), transpose8_halves(bottom));
    let mut out = [[_mm256_setzero_si256(); 8]; 2];
    let [low, high] = &mut out;
    for ((low, high), (top, bottom)) in low.iter_mut().zip(high).zip(top.into_iter().zip(bottom)) {
        *low = _mm256_permute2x128_si256::<0x20>(top, bottom);
        *high = _mm256_permute2x128_si256::<0x31>(top, bottom);
    }
    out
}

/// The transpose of 8 by 8 32-bit elements.
#[inline]
#[target_feature(enable = "avx2")]
fn transpose8([a, b, c, d, e, f, g, h]: [__m256i; 8]) -> [__m256i; 8] {
    let halves = |mut rows: [__m256i; 4]| {
        for _ in 0..2 {
            let [a, b, c, d] = rows;
            rows = [
                _mm256_unpacklo_epi32(a, c),
                _mm256_unpackhi_epi32(a, c),
                _mm256_unpacklo_epi32(b, d),
                _mm256_unpackhi_epi32(b, d),
            ];
        }
        rows
    };
    let ([a, b, c, d], [e, f, g, h]) = (halves([a, b, c, d]), halves([e, f, g, h]));
    [
        _mm256_permute2x128_si256::<0x20>(a, e),
        _mm256_permute2x128_si256::<0x20>(b, f),
        _mm256_permute2x128_si256::<0x20>(c, g),
        _mm256_permute2x128_si256::<0x20>(d, h),
        _mm256_permute2x128_si256::<0x31>(a, e),
        _mm256_permute2x128_si256::<0x31>(b, f),
        _mm256_permute2x128_si256::<0x31>(c, g),
        _mm256_permute2x128_si256::<0x31>(d, h),
    ]
}

/// The coefficients of a block and the rows of them that are not all 0.
#[derive(Clone, Copy)]
struct Coefficients<'a> {
    data: &'a [i32],
    /// The coefficients in a row, at most 32.
    width: usize,
    rows: usize,
}

impl<'a> Coefficients<'a> {
    #[inline]
    #[target_feature(enable = "avx2")]
    fn new(data: &'a [i32], width: usize, height: usize) -> Self {
        let zero = |row: &[i32]| {
            let mut any = _mm256_setzero_si256();
            if width == 4 {
                any = _mm256_castsi128_si256(load_half(row, 0));
            }
            for at in (0..width & !(LONGS - 1)).step_by(LONGS) {
                any = _mm256_or_si256(any, load(row, at));
            }
            _mm256_testz_si256(any, any) == 1
        };
        let mut rows = data.chunks_exact(width).take(height);
        let rows = rows.rposition(|row| !zero(row)).map_or(0, |r| r + 1);
        Coefficients { data, width, rows }
    }

    /// The only coefficient that is not 0, when that is the first.
    fn only_first(&self) -> Option<i32> {
        let (&first, rest) = self.data.get(..self.width)?.split_first()?;
        (self.rows == 1 && rest.iter().all(|&c| c == 0)).then_some(first)
    }

    /// The up to 8 coefficients from column `x` of row `y`; zeros past the
    /// last row.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn longs(&self, y: usize, x: usize) -> __m256i {
        let at = y * self.width + x;
        if y >= self.rows || x >= self.width {
            _mm256_setzero_si256()
        } else if self.width == 4 {
            _mm256_zextsi128_si256(load_half(self.data, at))
        } else {
            load(self.data, at)
        }
    }

    /// The up to 16 coefficients from column `x` of row `y`, clamped to 16
    /// bits.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn words(&self, y: usize, x: usize) -> __m256i {
        let v = _mm256_packs_epi32(self.longs(y, x), self.longs(y, x + LONGS));
        _mm256_permute4x64_epi64::<0b11_01_10_00>(v)
    }
}

#[target_feature(enable = "avx2")]
fn transform_add<P: Pixel, const AREA: usize>(
    plane: &mut PlaneMut<'_, P>,
    at: (usize, usize),
    block: &Block,
    dequant: &[i32],
    bit_depth: BitDepth,
) {
    let (w, h) = (1usize << block.log2w, 1usize << block.log2h);
    let coefficients = Coefficients::new(dequant, w.min(32), h.min(32));
    if coefficients.rows == 0 {
        return;
    }
    let max = _mm256_set1_epi16(bit_depth.max() as i16);
    if let (Kind::Dct, _, Kind::Dct, _) = block.parts
        && let Some(first) = coefficients.only_first()
    {
        let residual = _mm256_set1_epi16(only_dc(first, block, bit_depth));
        for i in 0..h {
            add_row(plane, (at.0, at.1 + i), w, max, residual);
        }
        return;
    }
    let mut residual = [0i16; AREA];
    let stride = w.max(WORDS);
    match block.log2w {
        2 => rows::<4>(block, coefficients, stride, &mut residual, bit_depth),
        3 => rows::<8>(block, coefficients, stride, &mut residual, bit_depth),
        4 => rows::<16>(block, coefficients, stride, &mut residual, bit_depth),
        5 => rows::<32>(block, coefficients, stride, &mut residual, bit_depth),
        _ => rows::<64>(block, coefficients, stride, &mut residual, bit_depth),
    }
    match block.log2h {
        2 => columns::<P, 4>(plane, at, block, w, &residual, stride, max),
        3 => columns::<P, 8>(plane, at, block, w, &residual, stride, max),
        4 => columns::<P, 16>(plane, at, block, w, &residual, stride, max),
        5 => columns::<P, 32>(plane, at, block, w, &residual, stride, max),
        _ => columns::<P, 64>(plane, at, block, w, &residual, stride, max),
    }
}

/// The value of every residual of a DCT block whose only coefficient is
/// `first`: `B` scales it by `cos128( 32 )` in each direction and every `H`
/// adds 0 to it.
fn only_dc(first: i32, block: &Block, bit_depth: BitDepth) -> i16 {
    let clamp = |v: i64, bits: u32| v.clamp(-(1 << (bits - 1)), (1 << (bits - 1)) - 1);
    let half = cos128(32);
    let mut v = clamp(i64::from(first), bit_depth.bits() + 8);
    if block.log2w.abs_diff(block.log2h) == 1 {
        v = round2(v * half, 12);
    }
    v = clamp(round2(v * half, 12), bit_depth.bits() + 8);
    v = clamp(round2(v, block.row_shift), 16);
    v = clamp(round2(v * half, 12), 16);
    round2(v, 4) as i16
}

/// Transforms the rows of `coefficients` that are not 0 into `residual`,
/// whose rows are `stride` apart.
#[inline]
#[target_feature(enable = "avx2")]
fn rows<const N: usize>(
    block: &Block,
    coefficients: Coefficients<'_>,
    stride: usize,
    residual: &mut [i16],
    bit_depth: BitDepth,
) {
    if block.wide {
        rows_of_longs::<N>(block, coefficients, stride, residual, bit_depth);
    } else {
        rows_of_words::<N>(block, coefficients, stride, residual);
    }
}

#[target_feature(enable = "avx2")]
fn rows_of_words<const N: usize>(
    block: &Block,
    coefficients: Coefficients<'_>,
    stride: usize,
    residual: &mut [i16],
) {
    let zero = _mm256_setzero_si256();
    let (_, _, kind, flip) = block.parts;
    let small = N <= 8 && block.log2h <= 3;
    let transpose = |lines| {
        if small {
            let [top, bottom] = lines;
            [transpose8_halves(top), bottom]
        } else {
            transpose16(lines)
        }
    };
    for y in (0..coefficients.rows).step_by(WORDS) {
        let mut words = Words { t: [zero; N] };
        for (k, t) in words.t.chunks_mut(WORDS).enumerate().take(2) {
            let mut lines = [[zero; 8]; 2];
            for (i, line) in lines.iter_mut().flatten().enumerate() {
                *line = coefficients.words(y + i, k * WORDS);
            }
            copy(t, transpose(lines).as_flattened());
        }
        if block.log2w.abs_diff(block.log2h) == 1 {
            let one = _mm256_set1_epi16(1);
            let factors = pair(cos128(32), 1 << 11);
            for t in &mut words.t {
                let low = _mm256_madd_epi16(_mm256_unpacklo_epi16(*t, one), factors);
                let high = _mm256_madd_epi16(_mm256_unpackhi_epi16(*t, one), factors);
                *t =
                    _mm256_packs_epi32(_mm256_srai_epi32::<12>(low), _mm256_srai_epi32::<12>(high));
            }
        }
        words.transform(kind, block.row_shift);
        if flip {
            words.t.reverse();
        }
        for (k, t) in words.t.chunks(WORDS).enumerate() {
            let mut lines = [[zero; 8]; 2];
            copy(lines.as_flattened_mut(), t);
            for (i, line) in transpose(lines).iter().flatten().enumerate() {
                store(residual, (y + i) * stride + k * WORDS, *line);
            }
        }
    }
}

#[target_feature(enable = "avx2")]
fn rows_of_longs<const N: usize>(
    block: &Block,
    coefficients: Coefficients<'_>,
    stride: usize,
    residual: &mut [i16],
    bit_depth: BitDepth,
) {
    let zero = _mm256_setzero_si256();
    let (_, _, kind, flip) = block.parts;
    let limit = 1 << (bit_depth.bits() + 7);
    let (min, max) = (_mm256_set1_epi32(-limit), _mm256_set1_epi32(limit - 1));
    for y in (0..coefficients.rows).step_by(LONGS) {
        let mut longs = Longs {
            t: [zero; N],
            min,
            max,
        };
        for (k, t) in longs.t.chunks_mut(LONGS).enumerate().take(4) {
            let mut lines = [zero; 8];
            for (i, line) in lines.iter_mut().enumerate() {
                let v = coefficients.longs(y + i, k * LONGS);
                *line = _mm256_min_epi32(_mm256_max_epi32(v, min), max);
            }
            copy(t, &transpose8(lines));
        }
        if block.log2w.abs_diff(block.log2h) == 1 {
            for t in &mut longs.t {
                *t = round12(Longs::<N>::times(*t, cos128(32)));
            }
        }
        longs.transform(kind, block.row_shift);
        if flip {
            longs.t.reverse();
        }
        for (k, t) in longs.t.chunks(LONGS).enumerate() {
            let mut lines = [zero; 8];
            copy(&mut lines, t);
            for (i, line) in transpose8(lines).into_iter().enumerate() {
                let line = _mm256_permute4x64_epi64::<0b1000>(_mm256_packs_epi32(line, line));
                let line = _mm256_castsi256_si128(line);
                store_half(residual, (y + i) * stride + k * LONGS, line);
            }
        }
    }
}

/// Transforms the `w` columns of `residual` and adds them to the samples of
/// `plane` at `(x, y)`.
#[target_feature(enable = "avx2")]
fn columns<P: Pixel, const N: usize>(
    plane: &mut PlaneMut<'_, P>,
    (x, y): (usize, usize),
    block: &Block,
    w: usize,
    residual: &[i16],
    stride: usize,
    max: __m256i,
) {
    let (kind, flip, _, _) = block.parts;
    for left in (0..w).step_by(WORDS) {
        let mut words = Words {
            t: [_mm256_setzero_si256(); N],
        };
        for (i, t) in words.t.iter_mut().enumerate() {
            *t = load(residual, i * stride + left);
        }
        words.transform(kind, 4);
        if flip {
            words.t.reverse();
        }
        for (i, &t) in words.t.iter().enumerate() {
            add_row(plane, (x + left, y + i), (w - left).min(WORDS), max, t);
        }
    }
}

/// Adds the 16 residuals to every 16 of the `w` samples at `(x, y)` of
/// `plane`.
#[inline]
#[target_feature(enable = "avx2")]
fn add_row<P: Pixel>(
    plane: &mut PlaneMut<'_, P>,
    (x, y): (usize, usize),
    w: usize,
    max: __m256i,
    residual: __m256i,
) {
    for to in plane.row_mut(x, y, w).chunks_mut(WORDS) {
        let v = _mm256_adds_epi16(load_row(to), residual);
        store_row(to, clip(v, max));
    }
}
