//! The sample filtering process of the loop filter (section 7.14.6), on the
//! 4 lines across an edge at once.

use core::arch::x86_64::*;

use super::{Avx2, load_four, store_four};
use crate::{BitDepth, FilterSize, Pass, Pixel, PlaneMut, Strength};

/// The lines filtered at once.
const LINES: usize = 4;
/// Where `q0` is in [`Lines`]; `p0` is before it.
const EDGE: usize = 7;

/// The samples across the edge, each vector holding the same place of every
/// line in its low 4 values.
type Lines = [__m128i; 2 * EDGE];

impl Avx2 {
    /// [`crate::loop_filter_edge`] of an edge whose `reach` samples on each
    /// side the caller checked, or `None`, with nothing written, for the 16
    /// sample filter of a chroma plane, which no stream has.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn loop_filter_edge<P: Pixel>(
        self,
        plane: &mut PlaneMut<'_, P>,
        at: (usize, usize),
        pass: Pass,
        reach: usize,
        size: FilterSize,
        chroma: bool,
        strength: Strength,
        bit_depth: BitDepth,
    ) -> Option<()> {
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe {
            match (size, chroma) {
                (FilterSize::Four, _) => edge::<P, 4>(plane, at, pass, reach, strength, bit_depth),
                (FilterSize::Eight, true) => {
                    edge::<P, 6>(plane, at, pass, reach, strength, bit_depth)
                }
                (FilterSize::Eight, false) => {
                    edge::<P, 8>(plane, at, pass, reach, strength, bit_depth)
                }
                (FilterSize::Sixteen, false) => {
                    edge::<P, 16>(plane, at, pass, reach, strength, bit_depth)
                }
                (FilterSize::Sixteen, true) => return None,
            }
        }
        Some(())
    }
}

/// The first of each 4 samples across the edge that are read or written
/// together, from the first sample of the filter's reach. Some overlap.
fn fours(reach: usize) -> &'static [usize] {
    match reach {
        2 => &[0],
        3 => &[0, 2],
        4 => &[0, 4],
        _ => &[0, 4, 8, 10],
    }
}

/// Exchanges the rows and columns of 4 by 4 values.
#[inline]
#[target_feature(enable = "avx2")]
fn transpose([a, b, c, d]: [__m128i; 4]) -> [__m128i; 4] {
    let (ab, cd) = (_mm_unpacklo_epi16(a, b), _mm_unpacklo_epi16(c, d));
    let (low, high) = (_mm_unpacklo_epi32(ab, cd), _mm_unpackhi_epi32(ab, cd));
    [
        low,
        _mm_unpackhi_epi64(low, low),
        high,
        _mm_unpackhi_epi64(high, high),
    ]
}

/// Filters the 4 lines with `LEN` the `filterLen` of section 7.14.6.2.
#[target_feature(enable = "avx2")]
fn edge<P: Pixel, const LEN: usize>(
    plane: &mut PlaneMut<'_, P>,
    (x, y): (usize, usize),
    pass: Pass,
    reach: usize,
    strength: Strength,
    bit_depth: BitDepth,
) {
    let stride = plane.stride;
    let first = EDGE - reach;
    let mut lines = [_mm_setzero_si128(); 2 * EDGE];
    let start = match pass {
        Pass::Horizontal => (y - reach) * stride + x,
        Pass::Vertical => y * stride + x - reach,
    };
    match pass {
        Pass::Horizontal => {
            let across = lines.iter_mut().skip(first).take(2 * reach);
            for (k, line) in across.enumerate() {
                *line = load_four(plane.data, start + k * stride);
            }
        }
        Pass::Vertical => {
            for &four in fours(reach) {
                let rows = [0, 1, 2, 3].map(|i| start + four + i * stride);
                let rows = [
                    load_four(plane.data, rows[0]),
                    load_four(plane.data, rows[1]),
                    load_four(plane.data, rows[2]),
                    load_four(plane.data, rows[3]),
                ];
                let columns = transpose(rows);
                for (to, column) in lines.iter_mut().skip(first + four).zip(columns) {
                    *to = column;
                }
            }
        }
    }
    if !filter::<LEN>(&mut lines, strength, bit_depth) {
        return;
    }
    match pass {
        Pass::Horizontal => {
            let across = lines.iter().skip(first).take(2 * reach);
            for (k, &line) in across.enumerate() {
                store_four(plane.data, start + k * stride, line);
            }
        }
        Pass::Vertical => {
            for &four in fours(reach) {
                let mut columns = [_mm_setzero_si128(); LINES];
                for (to, &column) in columns.iter_mut().zip(lines.iter().skip(first + four)) {
                    *to = column;
                }
                for (i, row) in transpose(columns).into_iter().enumerate() {
                    store_four(plane.data, start + four + i * stride, row);
                }
            }
        }
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn distance(a: __m128i, b: __m128i) -> __m128i {
    _mm_abs_epi16(_mm_sub_epi16(a, b))
}

/// `a` where `mask` is set, or else `b`.
#[inline]
#[target_feature(enable = "avx2")]
fn select(mask: __m128i, a: __m128i, b: __m128i) -> __m128i {
    _mm_blendv_epi8(b, a, mask)
}

/// Whether `mask` is set in any of the 4 lines.
#[inline]
#[target_feature(enable = "avx2")]
fn any(mask: __m128i) -> bool {
    _mm_movemask_epi8(mask) & 0xff != 0
}

/// The sample filtering process (section 7.14.6.1); whether it changed any
/// line.
#[inline]
#[target_feature(enable = "avx2")]
fn filter<const LEN: usize>(lines: &mut Lines, strength: Strength, bit_depth: BitDepth) -> bool {
    let [p6, p5, p4, p3, p2, p1, p0, q0, q1, q2, q3, q4, q5, q6] = *lines;
    let shift = bit_depth.bits() - 8;
    let threshold = |v: u8| _mm_set1_epi16(i16::from(v) << shift);
    let max = |a, b| _mm_max_epi16(a, b);

    let inner = max(distance(p1, p0), distance(q1, q0));
    let mut steps = inner;
    if LEN >= 6 {
        steps = max(steps, max(distance(p2, p1), distance(q2, q1)));
    }
    if LEN >= 8 {
        steps = max(steps, max(distance(p3, p2), distance(q3, q2)));
    }
    let across = distance(p0, q0);
    let across = _mm_add_epi16(
        _mm_add_epi16(across, across),
        _mm_srli_epi16::<1>(distance(p1, q1)),
    );
    let off = _mm_or_si128(
        _mm_cmpgt_epi16(steps, threshold(strength.limit)),
        _mm_cmpgt_epi16(across, threshold(strength.blimit)),
    );
    let on = _mm_cmpeq_epi16(off, _mm_setzero_si128());
    if !any(on) {
        return false;
    }

    let hev = _mm_cmpgt_epi16(inner, threshold(strength.thresh));
    let before = *lines;
    narrow(lines, hev, bit_depth);
    if LEN >= 6 {
        let mut far = max(
            max(distance(p1, p0), distance(q1, q0)),
            max(distance(p2, p0), distance(q2, q0)),
        );
        if LEN >= 8 {
            far = max(far, max(distance(p3, p0), distance(q3, q0)));
        }
        let rough = _mm_cmpgt_epi16(far, threshold(1));
        let flat = _mm_andnot_si128(rough, on);
        if any(flat) {
            let wide8 = match LEN {
                6 => wide::<2, 1, 3>(&before),
                _ => wide::<3, 0, 3>(&before),
            };
            for (line, wide) in lines.iter_mut().zip(wide8) {
                *line = select(flat, wide, *line);
            }
            if LEN == 16 {
                let far = max(
                    max(
                        max(distance(p4, p0), distance(q4, q0)),
                        max(distance(p5, p0), distance(q5, q0)),
                    ),
                    max(distance(p6, p0), distance(q6, q0)),
                );
                let flat2 = _mm_andnot_si128(_mm_cmpgt_epi16(far, threshold(1)), flat);
                if any(flat2) {
                    let wide16 = wide::<6, 1, 4>(&before);
                    for (line, wide) in lines.iter_mut().zip(wide16) {
                        *line = select(flat2, wide, *line);
                    }
                }
            }
        }
    }
    for (line, before) in lines.iter_mut().zip(before) {
        *line = select(on, *line, before);
    }
    true
}

/// The narrow filter process (section 7.14.6.3).
#[inline]
#[target_feature(enable = "avx2")]
fn narrow(lines: &mut Lines, hev: __m128i, bit_depth: BitDepth) {
    let [.., p1, p0, q0, q1, _, _, _, _, _] = lines;
    let half = 1i16 << (bit_depth.bits() - 1);
    let offset = _mm_set1_epi16(half);
    let (lowest, highest) = (_mm_set1_epi16(-half), _mm_set1_epi16(half - 1));
    let clamp = |v| _mm_min_epi16(_mm_max_epi16(v, lowest), highest);
    let signed = |v| _mm_sub_epi16(v, offset);
    let (ps1, ps0, qs0, qs1) = (signed(*p1), signed(*p0), signed(*q0), signed(*q1));
    let base = _mm_and_si128(hev, clamp(_mm_sub_epi16(ps1, qs1)));
    let step = _mm_sub_epi16(qs0, ps0);
    let step = _mm_add_epi16(step, _mm_add_epi16(step, step));
    let base = clamp(_mm_add_epi16(base, step));
    let filter1 = _mm_srai_epi16::<3>(clamp(_mm_add_epi16(base, _mm_set1_epi16(4))));
    let filter2 = _mm_srai_epi16::<3>(clamp(_mm_add_epi16(base, _mm_set1_epi16(3))));
    let sample = |v| _mm_add_epi16(clamp(v), offset);
    *q0 = sample(_mm_sub_epi16(qs0, filter1));
    *p0 = sample(_mm_add_epi16(ps0, filter2));
    let outer = _mm_srai_epi16::<1>(_mm_add_epi16(filter1, _mm_set1_epi16(1)));
    let outer = _mm_andnot_si128(hev, outer);
    *q1 = sample(_mm_sub_epi16(qs1, outer));
    *p1 = sample(_mm_add_epi16(ps1, outer));
}

/// The wide filter process (section 7.14.6.4) with its `n` and `n2`, and
/// `log2Size` as `SHIFT`; the samples it does not filter as they were.
///
/// The sum of the taps of weight 1 moves along the line, one sample in and
/// one out, and so does that of the middle taps, which count twice. A sum
/// is at most 16 samples of 12 bits, which fits 16 bits without a sign.
#[inline]
#[target_feature(enable = "avx2")]
fn wide<const N: usize, const N2: usize, const SHIFT: i32>(lines: &Lines) -> Lines {
    let zero = _mm_setzero_si128();
    let (first, last) = (EDGE - N - 1, EDGE + N);
    let at = |k: usize| lines.get(k.clamp(first, last)).copied().unwrap_or(zero);
    let mut result = *lines;
    let mut all = _mm_set1_epi16(1 << (SHIFT - 1));
    let start = EDGE - N;
    for k in 0..=2 * N {
        all = _mm_add_epi16(all, at((start + k).saturating_sub(N)));
    }
    let mut i = start;
    while i < EDGE + N {
        let mut sum = _mm_add_epi16(all, at(i));
        if N2 == 1 {
            sum = _mm_add_epi16(sum, _mm_add_epi16(at(i - 1), at(i + 1)));
        }
        if let Some(to) = result.get_mut(i) {
            *to = _mm_srl_epi16(sum, _mm_cvtsi32_si128(SHIFT));
        }
        all = _mm_sub_epi16(all, at(i.saturating_sub(N)));
        i += 1;
        all = _mm_add_epi16(all, at(i + N));
    }
    result
}
