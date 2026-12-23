//! The constrained directional enhancement filter (section 7.15).

use core::arch::x86_64::*;

use super::{Avx2, copy, load, load_half, load_quarter, load_samples, store, store_quarter};
use crate::sealed::SamplesMut;
use crate::tables::{CDEF_DIRECTIONS, CDEF_PRI_TAPS, CDEF_SEC_TAPS, DIV_TABLE};
use crate::{BitDepth, CdefStrength, Pixel, Plane, PlaneMut};

/// The samples the filter reads beyond the block on each side.
const REACH: usize = 2;
/// The distance between two rows of [`Around`].
const STRIDE: usize = 16;
/// The block's first sample in [`Around`].
const ORIGIN: usize = REACH * STRIDE + REACH;
/// A block and the samples around it.
type Around = [i16; (8 + 2 * REACH) * STRIDE];

/// A sample that is not available (`CdefAvailable` 0). It differs from
/// every sample by at least 25905, which no strength and damping that
/// [`Avx2::cdef_filter`] takes let through `constrain`.
const UNAVAILABLE: i16 = 30000;

impl Avx2 {
    /// [`crate::cdef_filter`] of a block the caller checked, or `None`,
    /// with nothing written, for a block that is not 4 or 8 samples a side
    /// or a strength beyond those a frame header can give.
    pub(crate) fn cdef_filter<P: Pixel>(
        self,
        src: &Plane<'_, P>,
        dst: &mut PlaneMut<'_, P>,
        (x, y): (usize, usize),
        (w, h): (usize, usize),
        strength: CdefStrength,
        bit_depth: BitDepth,
    ) -> Option<()> {
        let CdefStrength {
            pri, sec, damping, ..
        } = strength;
        let strengths = 0..=255;
        if !strengths.contains(&pri) || !strengths.contains(&sec) || !(0..=12).contains(&damping) {
            return None;
        }
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe {
            match (w, h) {
                (8, 4 | 8) => filter::<P, 8>(src, dst, (x, y), h, strength, bit_depth),
                (4, 4 | 8) => filter::<P, 4>(src, dst, (x, y), h, strength, bit_depth),
                _ => return None,
            }
        }
        Some(())
    }

    /// [`crate::cdef_direction`] of the 8x8 block at `(x, y)`, which the
    /// caller checked.
    pub(crate) fn cdef_direction<P: Pixel>(
        self,
        plane: &Plane<'_, P>,
        (x, y): (usize, usize),
        bit_depth: BitDepth,
    ) -> [i32; 8] {
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe { costs(plane, (x, y), bit_depth) }
    }
}

/// Copies the `W` by `h` block at `(x, y)` of `src` with the samples around
/// it, those outside `src` as [`UNAVAILABLE`].
#[inline]
#[target_feature(enable = "avx2")]
fn gather<P: Pixel, const W: usize>(
    src: &Plane<'_, P>,
    (x, y): (usize, usize),
    h: usize,
    around: &mut Around,
) {
    let rows = h + 2 * REACH;
    if x >= REACH && y >= REACH && x + W + REACH <= src.width && y + h + REACH <= src.height {
        let first = (y - REACH) * src.stride + x - REACH;
        if first + (rows - 1) * src.stride + STRIDE <= src.data.len() {
            for r in 0..rows {
                let row = load_samples(src.data, first + r * src.stride);
                store(around, r * STRIDE, row);
            }
            return;
        }
    }
    around.fill(UNAVAILABLE);
    let left = REACH.saturating_sub(x);
    let columns = (x + W + REACH).min(src.width) - (x + left - REACH);
    for (r, to) in around.chunks_exact_mut(STRIDE).take(rows).enumerate() {
        let Some(row) = (y + r).checked_sub(REACH).filter(|&row| row < src.height) else {
            continue;
        };
        let from = row * src.stride + x + left - REACH;
        let from = src.data.get(from..from + columns).unwrap_or_default();
        for (to, from) in to.iter_mut().skip(left).zip(from) {
            *to = from.get() as i16;
        }
    }
}

/// The samples `offset` from the 16 samples of a `W` wide block that start
/// at row `r`: 2 rows of 8, or 4 rows of 4.
#[inline]
#[target_feature(enable = "avx2")]
fn block_rows<const W: usize>(around: &Around, r: usize, offset: isize) -> __m256i {
    let at = |k: usize| (ORIGIN + (r + k) * STRIDE).wrapping_add_signed(offset);
    if W == 8 {
        return _mm256_set_m128i(load_half(around, at(1)), load_half(around, at(0)));
    }
    let two = |k| _mm_unpacklo_epi64(load_quarter(around, at(k)), load_quarter(around, at(k + 1)));
    _mm256_set_m128i(two(2), two(0))
}

/// `constrain` of section 7.15.3 for one threshold above 0.
#[derive(Clone, Copy)]
struct Constrain {
    threshold: __m256i,
    shift: __m128i,
}

impl Constrain {
    #[inline]
    #[target_feature(enable = "avx2")]
    fn new(threshold: i64, damping: i64) -> Self {
        let log2 = i64::from(threshold.max(1).ilog2());
        Constrain {
            threshold: _mm256_set1_epi16(threshold as i16),
            shift: _mm_cvtsi32_si128((damping - log2).max(0) as i32),
        }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn of(&self, difference: __m256i) -> __m256i {
        let size = _mm256_abs_epi16(difference);
        let most = _mm256_subs_epu16(self.threshold, _mm256_srl_epi16(size, self.shift));
        _mm256_sign_epi16(_mm256_min_epi16(most, size), difference)
    }
}

#[target_feature(enable = "avx2")]
fn filter<P: Pixel, const W: usize>(
    src: &Plane<'_, P>,
    dst: &mut PlaneMut<'_, P>,
    (x, y): (usize, usize),
    h: usize,
    strength: CdefStrength,
    bit_depth: BitDepth,
) {
    let mut around: Around = [0; (8 + 2 * REACH) * STRIDE];
    gather::<P, W>(src, (x, y), h, &mut around);
    let CdefStrength {
        pri,
        sec,
        damping,
        dir,
    } = strength;
    let set = usize::from((pri >> (bit_depth.bits() - 8)) & 1 == 1);
    let taps = |table: &[[u8; 2]; 2]| table.get(set).copied().unwrap_or_default();
    let offsets = |dir: usize| {
        let steps = CDEF_DIRECTIONS.get(dir & 7).copied().unwrap_or_default();
        steps.map(|[dy, dx]| isize::from(dy) * STRIDE as isize + isize::from(dx))
    };
    let along = offsets(dir);
    let across = [offsets(dir.wrapping_sub(2)), offsets(dir.wrapping_add(2))];
    let (pri_taps, sec_taps) = (taps(&CDEF_PRI_TAPS), taps(&CDEF_SEC_TAPS));
    let (primary, secondary) = (Constrain::new(pri, damping), Constrain::new(sec, damping));
    let unavailable = _mm256_set1_epi16(UNAVAILABLE);
    let around = &around;
    for r in (0..h).step_by(16 / W) {
        let middle = block_rows::<W>(around, r, 0);
        let (mut sum, mut low, mut high) = (_mm256_setzero_si256(), middle, middle);
        let mut tap = |offset: isize, constrain: &Constrain, weight: u8| {
            let mut both = _mm256_setzero_si256();
            for offset in [offset, -offset] {
                let samples = block_rows::<W>(around, r, offset);
                let constrained = constrain.of(_mm256_sub_epi16(samples, middle));
                both = _mm256_add_epi16(both, constrained);
                low = _mm256_min_epi16(low, samples);
                let missing = _mm256_cmpeq_epi16(samples, unavailable);
                high = _mm256_max_epi16(high, _mm256_andnot_si256(missing, samples));
            }
            let weight = _mm256_set1_epi16(i16::from(weight));
            sum = _mm256_add_epi16(sum, _mm256_mullo_epi16(both, weight));
        };
        // A strength of 0 adds nothing to the sum. Its samples can still
        // widen the range the result is clamped to, which then changes
        // nothing: the taps of the other strength weigh 12 sixteenths in
        // all, so the result lies between the samples they read.
        if pri != 0 {
            for (offset, weight) in along.into_iter().zip(pri_taps) {
                tap(offset, &primary, weight);
            }
        }
        if sec != 0 {
            for offsets in across {
                for (offset, weight) in offsets.into_iter().zip(sec_taps) {
                    tap(offset, &secondary, weight);
                }
            }
        }
        // 8 + sum - ( sum < 0 )
        let rounded = _mm256_add_epi16(
            _mm256_add_epi16(sum, _mm256_set1_epi16(8)),
            _mm256_srai_epi16::<15>(sum),
        );
        let v = _mm256_add_epi16(middle, _mm256_srai_epi16::<4>(rounded));
        let v = _mm256_max_epi16(_mm256_min_epi16(v, high), low);
        put_rows::<P, W>(dst, (x, y + r), v);
    }
}

/// Writes 16 samples as the rows from `(x, y)` of a block `W` wide.
#[inline]
#[target_feature(enable = "avx2")]
fn put_rows<P: Pixel, const W: usize>(
    dst: &mut PlaneMut<'_, P>,
    (x, y): (usize, usize),
    v: __m256i,
) {
    let halves = [_mm256_castsi256_si128(v), _mm256_extracti128_si256::<1>(v)];
    for (i, half) in halves.into_iter().enumerate() {
        if W == 8 {
            match P::samples_mut(dst.row_mut(x, y + i, 8)) {
                SamplesMut::Eight(row) => store_quarter(row, 0, _mm_packus_epi16(half, half)),
                SamplesMut::High(row) => super::store_half(row, 0, half),
            }
            continue;
        }
        let next = _mm_unpackhi_epi64(half, half);
        for (j, four) in [half, next].into_iter().enumerate() {
            let row = dst.row_mut(x, y + 2 * i + j, 4);
            match P::samples_mut(row) {
                SamplesMut::Eight(row) => {
                    let bytes = _mm_cvtsi128_si32(_mm_packus_epi16(four, four));
                    copy(row, &bytes.to_le_bytes());
                }
                SamplesMut::High(row) => store_quarter(row, 0, four),
            }
        }
    }
}

/// `cost[ ]` of the CDEF direction process (section 7.15.2).
///
/// `partial[ d ]` has up to 15 sums, one for each line of samples in
/// direction `d`. They are made by adding the rows of the block, each moved
/// by the columns its lines are displaced by, in a vector for the sums 0 to
/// 7 and one for 8 to 14.
#[target_feature(enable = "avx2")]
fn costs<P: Pixel>(plane: &Plane<'_, P>, (x, y): (usize, usize), bit_depth: BitDepth) -> [i32; 8] {
    let zero = _mm_setzero_si128();
    let mut rows = [zero; 8];
    let depth = _mm_cvtsi32_si128(bit_depth.bits() as i32 - 8);
    for (i, row) in rows.iter_mut().enumerate() {
        let samples = eight_samples(plane, x, y + i);
        *row = _mm_sub_epi16(_mm_srl_epi16(samples, depth), _mm_set1_epi16(128));
    }
    let backwards = _mm_setr_epi8(14, 15, 12, 13, 10, 11, 8, 9, 6, 7, 4, 5, 2, 3, 0, 1);
    // The sums of columns 0 and 1, 2 and 3, 4 and 5, 6 and 7, then zeros.
    let in_pairs = |row| _mm_packs_epi32(_mm_madd_epi16(row, _mm_set1_epi16(1)), zero);
    let mut lines = [Lines([zero; 2]); 6];
    let [d0, d1, d3, d4, d5, d7] = &mut lines;
    let mut columns = zero;
    let mut across = [zero; 8];
    for (i, (&row, across)) in rows.iter().zip(&mut across).enumerate() {
        let reversed = _mm_shuffle_epi8(row, backwards);
        d0.add(row, i);
        d4.add(reversed, i);
        d1.add(in_pairs(row), i);
        d3.add(in_pairs(reversed), i);
        d5.add(row, 3 - i / 2);
        d7.add(row, i / 2);
        columns = _mm_add_epi16(columns, row);
        *across = _mm_madd_epi16(row, _mm_set1_epi16(1));
    }
    let [a, b, c, d, e, f, g, h] = across;
    let rows_low = _mm_hadd_epi32(_mm_hadd_epi32(a, b), _mm_hadd_epi32(c, d));
    let rows_high = _mm_hadd_epi32(_mm_hadd_epi32(e, f), _mm_hadd_epi32(g, h));
    let squares = |v| _mm_madd_epi16(v, v);
    let eighth = i32::from(DIV_TABLE[8]);
    let cost2 = total(squares(_mm_packs_epi32(rows_low, rows_high))) * eighth;
    let cost6 = total(squares(columns)) * eighth;
    [
        d0.diagonal(),
        d1.oblique(),
        cost2,
        d3.oblique(),
        d4.diagonal(),
        d5.oblique(),
        cost6,
        d7.oblique(),
    ]
}

/// The 8 samples from `(x, y)`, which are inside `plane`, in 16 bits.
#[inline]
#[target_feature(enable = "avx2")]
fn eight_samples<P: Pixel>(plane: &Plane<'_, P>, x: usize, y: usize) -> __m128i {
    use crate::sealed::Samples;
    let at = y * plane.stride + x;
    match P::samples(plane.data) {
        Samples::Eight(s) => _mm_cvtepu8_epi16(load_quarter(s, at)),
        Samples::High(s) => load_half(s, at),
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn total(v: __m128i) -> i32 {
    let v = _mm_add_epi32(v, _mm_shuffle_epi32::<0b01_00_11_10>(v));
    _mm_cvtsi128_si32(_mm_add_epi32(v, _mm_shuffle_epi32::<0b10_11_00_01>(v)))
}

/// `partial[ d ][ 0 ]` to `[ 7 ]` of a direction, then `[ 8 ]` to `[ 14 ]`.
#[derive(Clone, Copy)]
struct Lines([__m128i; 2]);

impl Lines {
    /// Adds the 8 values of `v` to the sums from `first`, below 8.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn add(&mut self, v: __m128i, first: usize) {
        // Byte k of the first vector takes byte k - 2 * first of `v`, and
        // of the second byte k + 16 - 2 * first; an index whose top bit is
        // set gives 0.
        let bytes = _mm_setr_epi8(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
        let by = 2 * first as i8;
        let low = _mm_shuffle_epi8(v, _mm_sub_epi8(bytes, _mm_set1_epi8(by)));
        // Indexes from 16 on get their top bit from the addition.
        let high = _mm_add_epi8(bytes, _mm_set1_epi8(16 - by));
        let past = _mm_cmpgt_epi8(high, _mm_set1_epi8(15));
        let high = _mm_shuffle_epi8(v, _mm_or_si128(high, past));
        self.0 = [
            _mm_add_epi16(self.0[0], low),
            _mm_add_epi16(self.0[1], high),
        ];
    }

    /// The cost of the 15 lines of a diagonal, of 1 to 8 and back to 1
    /// samples.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn diagonal(&self) -> i32 {
        let [low, high] = self.0;
        // Sums 14 to 8, then 0.
        let backwards = _mm_setr_epi8(12, 13, 10, 11, 8, 9, 6, 7, 4, 5, 2, 3, 0, 1, -1, -1);
        let high = _mm_shuffle_epi8(high, backwards);
        let div = DIV_TABLE.map(i32::from);
        let first = _mm_unpacklo_epi16(low, high);
        let last = _mm_unpackhi_epi16(low, high);
        total(_mm_add_epi32(
            _mm_mullo_epi32(
                _mm_madd_epi16(first, first),
                _mm_setr_epi32(div[1], div[2], div[3], div[4]),
            ),
            _mm_mullo_epi32(
                _mm_madd_epi16(last, last),
                _mm_setr_epi32(div[5], div[6], div[7], div[8]),
            ),
        ))
    }

    /// The cost of the 11 lines of an oblique direction, the middle 5 of 8
    /// samples and the others of 2, 4 and 6.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn oblique(&self) -> i32 {
        let [low, high] = self.0;
        let div = DIV_TABLE.map(i32::from);
        // Sums 0 to 3 beside 10, 9 and 8 and a 0.
        let backwards = _mm_setr_epi8(4, 5, 2, 3, 0, 1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1);
        let ends = _mm_unpacklo_epi16(low, _mm_shuffle_epi8(high, backwards));
        let middle = _mm_srli_si128::<8>(low);
        total(_mm_add_epi32(
            _mm_mullo_epi32(
                _mm_madd_epi16(ends, ends),
                _mm_setr_epi32(div[2], div[4], div[6], div[8]),
            ),
            _mm_mullo_epi32(_mm_madd_epi16(middle, middle), _mm_set1_epi32(div[8])),
        ))
    }
}
