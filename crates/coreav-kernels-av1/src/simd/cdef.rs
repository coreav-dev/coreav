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
        (x, y, to_y): (usize, usize, usize),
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
                (8, 4 | 8) => filter::<P, 8>(src, dst, (x, y), to_y, h, strength, bit_depth),
                (4, 4 | 8) => filter::<P, 4>(src, dst, (x, y), to_y, h, strength, bit_depth),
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
    to_y: usize,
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
        put_rows::<P, W>(dst, (x, to_y + r), v);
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

/// The bytes of a row of 8 values, in both halves of a vector, that a row
/// moved by 0 to 7 lines adds to the sums 0 to 7 and 8 to 15.
static MOVED: [[i8; 32]; 8] = moved();

#[expect(clippy::indexing_slicing, reason = "evaluated when compiling")]
const fn moved() -> [[i8; 32]; 8] {
    let mut moved = [[-1; 32]; 8];
    let mut i = 0;
    while i < 8 * 16 {
        let (by, byte) = (i / 16, i % 16);
        moved[by][2 * by + byte] = byte as i8;
        i += 1;
    }
    moved
}

/// `cost[ ]` of the CDEF direction process (section 7.15.2).
///
/// `partial[ d ]` has up to 15 sums, one for each line of samples in
/// direction `d`. They are made in one vector by adding the rows of the
/// block, each moved by the columns its lines are displaced by.
#[target_feature(enable = "avx2")]
fn costs<P: Pixel>(plane: &Plane<'_, P>, (x, y): (usize, usize), bit_depth: BitDepth) -> [i32; 8] {
    let mut rows = [_mm_setzero_si128(); 8];
    let depth = _mm_cvtsi32_si128(bit_depth.bits() as i32 - 8);
    for (i, row) in rows.iter_mut().enumerate() {
        let samples = eight_samples(plane, x, y + i);
        *row = _mm_sub_epi16(_mm_srl_epi16(samples, depth), _mm_set1_epi16(128));
    }
    let one = _mm256_set1_epi16(1);
    let backwards = _mm256_broadcastsi128_si256(_mm_setr_epi8(
        14, 15, 12, 13, 10, 11, 8, 9, 6, 7, 4, 5, 2, 3, 0, 1,
    ));
    let zero = _mm256_setzero_si256();
    let add = |sums: &mut __m256i, row: __m256i, moved: &[i8; 32]| {
        *sums = _mm256_add_epi16(*sums, _mm256_shuffle_epi8(row, load(moved, 0)));
    };
    let [mut d0, mut d1, mut d3, mut d4, mut d5, mut d7] = [zero; 6];
    for (&row, moved) in rows.iter().zip(&MOVED) {
        let row = _mm256_broadcastsi128_si256(row);
        let reversed = _mm256_shuffle_epi8(row, backwards);
        add(&mut d0, row, moved);
        add(&mut d4, reversed, moved);
        // The sums of columns 0 and 1, 2 and 3, 4 and 5, 6 and 7, then zeros.
        let pairs = _mm256_packs_epi32(_mm256_madd_epi16(row, one), zero);
        add(&mut d1, pairs, moved);
        let pairs = _mm256_packs_epi32(_mm256_madd_epi16(reversed, one), zero);
        add(&mut d3, pairs, moved);
    }
    let [a, b, c, d, e, f, g, h] = rows;
    let mut columns = _mm_setzero_si128();
    let twos = [(a, b), (c, d), (e, f), (g, h)];
    for ((first, second), (up, down)) in twos
        .into_iter()
        .zip(MOVED.iter().zip(MOVED.iter().take(4).rev()))
    {
        let both = _mm_add_epi16(first, second);
        columns = _mm_add_epi16(columns, both);
        let both = _mm256_broadcastsi128_si256(both);
        add(&mut d5, both, down);
        add(&mut d7, both, up);
    }
    let sums = |upper, lower| _mm256_madd_epi16(_mm256_set_m128i(lower, upper), one);
    let sums = _mm256_hadd_epi32(
        _mm256_hadd_epi32(sums(a, e), sums(b, f)),
        _mm256_hadd_epi32(sums(c, g), sums(d, h)),
    );
    let squares = _mm256_mullo_epi32(sums, sums);
    let straight = _mm256_set_m128i(
        _mm_madd_epi16(columns, columns),
        _mm_add_epi32(
            _mm256_castsi256_si128(squares),
            _mm256_extracti128_si256::<1>(squares),
        ),
    );
    let straight = _mm256_mullo_epi32(straight, _mm256_set1_epi32(DIV_TABLE[8].into()));
    let costs = _mm256_hadd_epi32(
        _mm256_hadd_epi32(diagonal(d0, d4), oblique(d1, d5)),
        _mm256_hadd_epi32(straight, oblique(d3, d7)),
    );
    let mut cost = [0; 8];
    store(&mut cost, 0, costs);
    cost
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

/// `Div_Table` at 4 lines, for the two directions of a vector.
#[inline]
#[target_feature(enable = "avx2")]
fn div(lines: [usize; 4]) -> __m256i {
    let [a, b, c, d] = lines.map(|n| DIV_TABLE.get(n).copied().map_or(0, i32::from));
    _mm256_broadcastsi128_si256(_mm_setr_epi32(a, b, c, d))
}

/// The parts of the costs of two diagonals from their 15 sums, of 1 to 8 and
/// back to 1 samples: 4 for each.
#[inline]
#[target_feature(enable = "avx2")]
fn diagonal(first: __m256i, second: __m256i) -> __m256i {
    let low = _mm256_permute2x128_si256::<0x20>(first, second);
    let high = _mm256_permute2x128_si256::<0x31>(first, second);
    // Sums 14 to 8, then 0.
    let backwards = _mm_setr_epi8(12, 13, 10, 11, 8, 9, 6, 7, 4, 5, 2, 3, 0, 1, -1, -1);
    let high = _mm256_shuffle_epi8(high, _mm256_broadcastsi128_si256(backwards));
    let few = _mm256_unpacklo_epi16(low, high);
    let many = _mm256_unpackhi_epi16(low, high);
    _mm256_add_epi32(
        _mm256_mullo_epi32(_mm256_madd_epi16(few, few), div([1, 2, 3, 4])),
        _mm256_mullo_epi32(_mm256_madd_epi16(many, many), div([5, 6, 7, 8])),
    )
}

/// The parts of the costs of two oblique directions from their 11 sums, the
/// middle 5 of 8 samples and the others of 2, 4 and 6: 4 for each.
#[inline]
#[target_feature(enable = "avx2")]
fn oblique(first: __m256i, second: __m256i) -> __m256i {
    let low = _mm256_permute2x128_si256::<0x20>(first, second);
    let high = _mm256_permute2x128_si256::<0x31>(first, second);
    // Sums 0 to 3 beside 10, 9 and 8 and a 0.
    let backwards = _mm_setr_epi8(4, 5, 2, 3, 0, 1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1);
    let high = _mm256_shuffle_epi8(high, _mm256_broadcastsi128_si256(backwards));
    let ends = _mm256_unpacklo_epi16(low, high);
    let middle = _mm256_srli_si256::<8>(low);
    _mm256_add_epi32(
        _mm256_mullo_epi32(_mm256_madd_epi16(ends, ends), div([2, 4, 6, 8])),
        _mm256_mullo_epi32(_mm256_madd_epi16(middle, middle), div([8; 4])),
    )
}
