#![allow(unsafe_code)]

use super::{Avx2, rows};
use crate::transform::ABSOLUTE_UNIT;
use std::arch::x86_64::*;
use std::ops::Range;

/// What the motion search of one block reads.
#[derive(Clone, Copy)]
pub(crate) struct Area<'a> {
    pub(crate) source: &'a [u8],
    pub(crate) source_stride: usize,
    /// The luma plane and its half-sample planes.
    pub(crate) planes: &'a [u8],
    pub(crate) stride: usize,
    pub(crate) shape: (usize, usize),
    /// Where the two planes start whose average is the prediction at each
    /// quarter-sample position, by its column and then its row.
    pub(crate) starts: &'a [[Range<usize>; 2]; 16],
    /// The column and row of the vector 0 in each plane.
    pub(crate) origin: [i32; 2],
    /// The last column and row a block may start at.
    pub(crate) last: [i32; 2],
    pub(crate) predictor: [i32; 2],
    /// The rate of each component of a vector difference, for magnitudes up
    /// to the first that has a suffix.
    pub(crate) rates: [&'a [u32; 10]; 2],
    /// The weight of a rate, in 1/[`ABSOLUTE_UNIT`].
    pub(crate) weight: u64,
}

/// An integer below 2^51 times this, rounded down, is the integer divided by
/// [`ABSOLUTE_UNIT`], rounded down: the relative error of this double is 2^-60,
/// so the product of a multiple rounds to the exact quotient.
const RECIPROCAL: f64 = 1.0 / ABSOLUTE_UNIT as f64;

/// The bits of a key's score and of its rate.
const FIELD: i32 = 19;

/// Four points of a search pattern, as columns and rows in steps.
pub(crate) type Points = [[i32; 4]; 2];

/// An [`Area`] whose sizes the kernels accept.
#[derive(Clone, Copy)]
pub(crate) struct Probes<'a> {
    area: Area<'a>,
    /// The last offset in the planes a block may start at.
    limit: usize,
    weight: f64,
}

impl Avx2 {
    /// The kernels for `area`, or none when a block's rows leave the source or
    /// the planes at every offset, or a value could leave its lane.
    pub(crate) fn probes(self, area: Area<'_>) -> Option<Probes<'_>> {
        let (width, height) = area.shape;
        let [right, bottom] = area.last.map(usize::try_from);
        let furthest = bottom.ok()?.checked_mul(area.stride)?;
        let extent = |stride: usize| (height - 1).checked_mul(stride)?.checked_add(width);
        if !matches!(width, 4 | 8 | 16)
            || !(1..=16).contains(&height)
            || area.source_stride < width
            || area.stride < width
            || i32::try_from(furthest.checked_add(right.ok()?)?).is_err()
            || area.origin.iter().any(|v| !(0..=1 << 24).contains(v))
            || !(-8192..=8191).contains(&area.predictor[0])
            || !(-2048..=2047).contains(&area.predictor[1])
            || area.weight >> 30 != 0
            || extent(area.source_stride)? > area.source.len()
        {
            return None;
        }
        Some(Probes {
            area,
            limit: area.planes.len().checked_sub(extent(area.stride)?)?,
            weight: area.weight as f64,
        })
    }
}

impl Probes<'_> {
    /// The keys of the vectors with these columns and rows, 0 for a vector
    /// outside the range of the level, or none when a block leaves the planes
    /// or a score or rate its field.
    #[inline]
    pub(crate) fn keys(&self, [x, y]: [[i32; 4]; 2]) -> Option<[u64; 4]> {
        unsafe {
            match self.area.shape.0 {
                4 => four::<4>(self, x, y),
                8 => four::<8>(self, x, y),
                _ => four::<16>(self, x, y),
            }
        }
    }

    /// Ranks `points` around `origin`, `step` apart, into the best two keys
    /// and gives the best of theirs, or none as [`Probes::keys`] does. A key
    /// already ranked changes nothing.
    #[inline]
    pub(crate) fn ring(
        &self,
        origin: [i32; 2],
        step: i32,
        points: &[Points],
        ranked: &mut [u64; 2],
    ) -> Option<u64> {
        unsafe {
            match self.area.shape.0 {
                4 => ring::<4>(self, origin, step, points, ranked),
                8 => ring::<8>(self, origin, step, points, ranked),
                _ => ring::<16>(self, origin, step, points, ranked),
            }
        }
    }
}

#[target_feature(enable = "avx2")]
fn load(v: &[i32; 4]) -> __m128i {
    unsafe { _mm_loadu_si128(v.as_ptr().cast()) }
}

#[target_feature(enable = "avx2")]
fn store(v: __m128i) -> [u32; 4] {
    let mut out = [0; 4];
    unsafe { _mm_storeu_si128(out.as_mut_ptr().cast(), v) };
    out
}

#[target_feature(enable = "avx2")]
fn store_keys(v: __m256i) -> [u64; 4] {
    let mut out = [0; 4];
    unsafe { _mm256_storeu_si256(out.as_mut_ptr().cast(), v) };
    out
}

#[target_feature(enable = "avx2")]
unsafe fn four<const W: usize>(at: &Probes<'_>, x: [i32; 4], y: [i32; 4]) -> Option<[u64; 4]> {
    Some(store_keys(unsafe { keys::<W>(at, load(&x), load(&y)) }?))
}

#[target_feature(enable = "avx2")]
unsafe fn ring<const W: usize>(
    at: &Probes<'_>,
    origin: [i32; 2],
    step: i32,
    points: &[Points],
    ranked: &mut [u64; 2],
) -> Option<u64> {
    let step = _mm_set1_epi32(step);
    let [x, y] = origin.map(|v| _mm_set1_epi32(v));
    let [mut first, mut second] = *ranked;
    let mut most = 0;
    for [columns, rows] in points {
        let x = _mm_add_epi32(x, _mm_mullo_epi32(load(columns), step));
        let y = _mm_add_epi32(y, _mm_mullo_epi32(load(rows), step));
        for key in store_keys(unsafe { keys::<W>(at, x, y) }?) {
            second = if key < first {
                second.max(key)
            } else if key > first {
                first
            } else {
                second
            };
            first = first.max(key);
            most = most.max(key);
        }
    }
    *ranked = [first, second];
    Some(most)
}

/// The rates of four values of one component of a vector difference, and of
/// their prefixes alone.
#[target_feature(enable = "avx2")]
fn rates(row: &[u32; 10], difference: __m128i) -> [__m128i; 2] {
    let magnitude = _mm_abs_epi32(difference);
    let at = _mm_min_epi32(magnitude, _mm_set1_epi32(9));
    let (low, high) = unsafe {
        (
            _mm256_loadu_si256(row.as_ptr().cast()),
            _mm256_loadu_si256(row.as_ptr().add(2).cast()),
        )
    };
    let pick = |v: __m256i, at: __m128i| {
        _mm256_castsi256_si128(_mm256_permutevar8x32_epi32(v, _mm256_castsi128_si256(at)))
    };
    let prefix = _mm_blendv_epi8(
        pick(low, at),
        pick(high, _mm_sub_epi32(at, _mm_set1_epi32(2))),
        _mm_cmpgt_epi32(at, _mm_set1_epi32(7)),
    );
    // The suffix of 9 + n has two more bypass bins, 512 in 1/256 bit, than
    // that of 9 for each doubling of 8 up to 8 + n: the exponent of a float.
    let suffix = _mm_add_epi32(_mm_sub_epi32(magnitude, at), _mm_set1_epi32(8));
    let exponent = _mm_srli_epi32::<23>(_mm_castps_si128(_mm_cvtepi32_ps(suffix)));
    let doublings = _mm_sub_epi32(exponent, _mm_set1_epi32(127 + 3));
    [
        _mm_add_epi32(prefix, _mm_slli_epi32::<9>(doublings)),
        prefix,
    ]
}

/// The keys of four vectors, in the layout of the search's `Probed`.
///
/// # Safety
///
/// `at` comes from [`Avx2::probes`], and `W` is its width.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn keys<const W: usize>(at: &Probes<'_>, x: __m128i, y: __m128i) -> Option<__m256i> {
    let Probes {
        ref area,
        limit,
        weight,
    } = *at;
    let place = |v: __m128i, origin: i32, last: i32| {
        let v = _mm_add_epi32(_mm_srai_epi32::<2>(v), _mm_set1_epi32(origin));
        _mm_min_epi32(_mm_max_epi32(v, _mm_setzero_si128()), _mm_set1_epi32(last))
    };
    let offsets = store(_mm_add_epi32(
        _mm_mullo_epi32(
            place(y, area.origin[1], area.last[1]),
            _mm_set1_epi32(area.stride as i32),
        ),
        place(x, area.origin[0], area.last[0]),
    ));
    let three = _mm_set1_epi32(3);
    let phases = store(_mm_or_si128(
        _mm_and_si128(x, three),
        _mm_slli_epi32::<2>(_mm_and_si128(y, three)),
    ));
    let mut blocks = [[0; 4]; 2];
    let [first, second] = &mut blocks;
    let mut furthest = 0;
    let mut averaged = false;
    for (((first, second), offset), phase) in first.iter_mut().zip(second).zip(offsets).zip(phases)
    {
        let [a, b] = area.starts.get(phase as usize)?;
        *first = a.start.checked_add(offset as usize)?;
        *second = b.start.checked_add(offset as usize)?;
        furthest = furthest.max(*first).max(*second);
        averaged |= a.start != b.start;
    }
    if furthest > limit {
        return None;
    }
    let sads = unsafe {
        if averaged {
            sads::<W, true>(area, blocks)
        } else {
            sads::<W, false>(area, blocks)
        }
    };

    let [px, py] = area.predictor;
    let [a, a_prefix] = rates(area.rates[0], _mm_sub_epi32(x, _mm_set1_epi32(px)));
    let [b, b_prefix] = rates(area.rates[1], _mm_sub_epi32(y, _mm_set1_epi32(py)));
    let rate = _mm_add_epi32(a, b);
    let cost = _mm256_cvttpd_epi32(_mm256_mul_pd(
        _mm256_add_pd(
            _mm256_mul_pd(_mm256_cvtepi32_pd(rate), _mm256_set1_pd(weight)),
            _mm256_set1_pd((ABSOLUTE_UNIT / 2) as f64),
        ),
        _mm256_set1_pd(RECIPROCAL),
    ));
    let score = _mm_add_epi32(cost, sads);

    let column = _mm_add_epi32(x, _mm_set1_epi32(8192));
    let row = _mm_add_epi32(y, _mm_set1_epi32(2048));
    let valid = _mm_cmpeq_epi32(
        _mm_or_si128(_mm_srli_epi32::<14>(column), _mm_srli_epi32::<12>(row)),
        _mm_setzero_si128(),
    );
    // The score with all its bits set would make a key of 0, and a cost past
    // 32 bits converts to the least integer.
    let past = _mm_srli_epi32::<FIELD>(_mm_or_si128(
        _mm_or_si128(rate, _mm_or_si128(a_prefix, b_prefix)),
        _mm_add_epi32(score, _mm_set1_epi32(1)),
    ));
    if _mm_testz_si128(past, valid) == 0 {
        return None;
    }
    let vector = _mm_or_si128(_mm_slli_epi32::<12>(column), row);
    let key = _mm256_or_si256(
        _mm256_slli_epi64::<45>(_mm256_cvtepu32_epi64(score)),
        _mm256_or_si256(
            _mm256_slli_epi64::<26>(_mm256_cvtepu32_epi64(rate)),
            _mm256_cvtepu32_epi64(vector),
        ),
    );
    Some(_mm256_andnot_si256(key, _mm256_cvtepi32_epi64(valid)))
}

/// The sums of absolute differences between the source block and four blocks,
/// each the rounded average of the blocks at two offsets when `AVERAGED`, and
/// otherwise the first of them.
///
/// # Safety
///
/// `area` passed [`Avx2::probes`], `W` is its width, and no offset is past the
/// limit found there.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn sads<const W: usize, const AVERAGED: bool>(
    area: &Area<'_>,
    [first, second]: [[usize; 4]; 2],
) -> __m128i {
    let (planes, source) = (area.planes.as_ptr(), area.source.as_ptr());
    let (stride, height) = (area.stride, area.shape.1);
    let mut sums = [_mm_setzero_si128(); 4];
    let mut y = 0;
    while y < height {
        let paired = W < 16 && y + 1 < height;
        let read = |at: usize| unsafe { rows(planes.add(at + y * stride), stride, W, paired) };
        let samples = unsafe {
            rows(
                source.add(y * area.source_stride),
                area.source_stride,
                W,
                paired,
            )
        };
        for ((sum, a), b) in sums.iter_mut().zip(first).zip(second) {
            let block = if AVERAGED {
                _mm_avg_epu8(read(a), read(b))
            } else {
                read(a)
            };
            *sum = _mm_add_epi64(*sum, _mm_sad_epu8(samples, block));
        }
        y += 1 + usize::from(paired);
    }
    let pair = |a, b| _mm_add_epi64(_mm_unpacklo_epi64(a, b), _mm_unpackhi_epi64(a, b));
    let [a, b, c, d] = sums;
    _mm_castps_si128(_mm_shuffle_ps::<0b10_00_10_00>(
        _mm_castsi128_ps(pair(a, b)),
        _mm_castsi128_ps(pair(c, d)),
    ))
}
