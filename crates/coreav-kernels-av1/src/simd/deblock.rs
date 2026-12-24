//! The sample filtering process of the loop filter (section 7.14.6), on up
//! to 16 lines across an edge at once.

use core::arch::x86_64::*;

use super::{
    Avx2, load_four, load_half, load_quarter, load_samples, store_four, store_half, store_quarter,
    store_row,
};
use crate::sealed::{Samples, SamplesMut};
use crate::{BitDepth, FilterSize, Pass, Pixel, PlaneMut, Strength};

/// Where `q0` is in [`Lines`]; `p0` is before it.
const EDGE: usize = 8;

/// The 8 samples on each side of the edge, each vector holding the same
/// place of every line.
type Lines = [__m256i; 2 * EDGE];

impl Avx2 {
    /// [`crate::loop_filter_edge`] of an edge whose lines the caller checked,
    /// or `None`, with nothing written, when they are not a multiple of 4,
    /// for the 16 sample filter of a chroma plane, which no stream has, and
    /// when the 4 samples on each side of a vertical edge, or 8 for the 16
    /// sample filter, are not all inside, which they are at every edge of a
    /// frame.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn loop_filter_edge<P: Pixel>(
        self,
        plane: &mut PlaneMut<'_, P>,
        at: (usize, usize),
        pass: Pass,
        lines: usize,
        size: FilterSize,
        chroma: bool,
        strength: Strength,
        bit_depth: BitDepth,
    ) -> Option<()> {
        let side = if size == FilterSize::Sixteen { 8 } else { 4 };
        let inside = match pass {
            Pass::Vertical => plane.holds(at.0.checked_sub(side)?, at.1, 2 * side, lines),
            Pass::Horizontal => true,
        };
        if !inside || !lines.is_multiple_of(4) {
            return None;
        }
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe {
            match (size, chroma) {
                (FilterSize::Four, _) => run::<P, 4>(plane, at, pass, lines, strength, bit_depth),
                (FilterSize::Eight, true) => {
                    run::<P, 6>(plane, at, pass, lines, strength, bit_depth)
                }
                (FilterSize::Eight, false) => {
                    run::<P, 8>(plane, at, pass, lines, strength, bit_depth)
                }
                (FilterSize::Sixteen, false) => {
                    run::<P, 16>(plane, at, pass, lines, strength, bit_depth)
                }
                (FilterSize::Sixteen, true) => return None,
            }
        }
        Some(())
    }
}

/// Filters `lines` lines, a multiple of 4, with `LEN` the `filterLen` of
/// section 7.14.6.2.
#[target_feature(enable = "avx2")]
fn run<P: Pixel, const LEN: usize>(
    plane: &mut PlaneMut<'_, P>,
    (x, y): (usize, usize),
    pass: Pass,
    lines: usize,
    strength: Strength,
    bit_depth: BitDepth,
) {
    let stride = plane.stride;
    let mut done = 0;
    while done < lines {
        let start = match pass {
            Pass::Horizontal => y * stride + x + done,
            Pass::Vertical => (y + done) * stride + x,
        };
        let data = &mut *plane.data;
        done += match (pass, lines - done) {
            (Pass::Horizontal, 16..) => {
                horizontal::<P, LEN, 16>(data, start, stride, strength, bit_depth)
            }
            (Pass::Horizontal, 8..) => {
                horizontal::<P, LEN, 8>(data, start, stride, strength, bit_depth)
            }
            (Pass::Horizontal, _) => {
                horizontal::<P, LEN, 4>(data, start, stride, strength, bit_depth)
            }
            (Pass::Vertical, 16..) => {
                vertical::<P, LEN, 16>(data, start, stride, strength, bit_depth)
            }
            (Pass::Vertical, 8..) => {
                vertical::<P, LEN, 8>(data, start, stride, strength, bit_depth)
            }
            (Pass::Vertical, _) => vertical::<P, LEN, 4>(data, start, stride, strength, bit_depth),
        };
    }
}

/// Filters `N` lines across the horizontal edge above `start`: `N`.
#[target_feature(enable = "avx2")]
fn horizontal<P: Pixel, const LEN: usize, const N: usize>(
    data: &mut [P],
    start: usize,
    stride: usize,
    strength: Strength,
    bit_depth: BitDepth,
) -> usize {
    let reach = match LEN {
        4 => 2,
        6 => 3,
        8 => 4,
        _ => 7,
    };
    let start = start - reach * stride;
    let mut lines = [_mm256_setzero_si256(); 2 * EDGE];
    let across = lines.iter_mut().skip(EDGE - reach).take(2 * reach);
    for (k, line) in across.enumerate() {
        *line = load_lines::<P, N>(data, start + k * stride);
    }
    if filter::<LEN, N>(&mut lines, strength, bit_depth) {
        let across = lines.iter().skip(EDGE - reach).take(2 * reach);
        for (k, &line) in across.enumerate() {
            store_lines::<P, N>(data, start + k * stride, line);
        }
    }
    N
}

/// Filters `N` lines across the vertical edge left of `start`: `N`.
#[target_feature(enable = "avx2")]
fn vertical<P: Pixel, const LEN: usize, const N: usize>(
    data: &mut [P],
    start: usize,
    stride: usize,
    strength: Strength,
    bit_depth: BitDepth,
) -> usize {
    // The eights of samples from the first of `Lines` that are read.
    let eights: &[usize] = if LEN == 16 { &[0, 8] } else { &[4] };
    let mut lines = [_mm256_setzero_si256(); 2 * EDGE];
    for &eight in eights {
        let start = start + eight - EDGE;
        let mut rows = [_mm256_setzero_si256(); 8];
        for (i, row) in rows.iter_mut().enumerate().take(N) {
            let first = load_eight(data, start + i * stride);
            *row = if N == 16 {
                let second = load_eight(data, start + (i + 8) * stride);
                _mm256_inserti128_si256::<1>(_mm256_castsi128_si256(first), second)
            } else {
                _mm256_castsi128_si256(first)
            };
        }
        for (line, column) in lines.iter_mut().skip(eight).zip(transpose(rows)) {
            *line = column;
        }
    }
    if filter::<LEN, N>(&mut lines, strength, bit_depth) {
        for &eight in eights {
            let start = start + eight - EDGE;
            let mut columns = [_mm256_setzero_si256(); 8];
            for (column, &line) in columns.iter_mut().zip(lines.iter().skip(eight)) {
                *column = line;
            }
            for (i, row) in transpose(columns).into_iter().enumerate().take(N) {
                store_eight(data, start + i * stride, _mm256_castsi256_si128(row));
                if N == 16 {
                    let second = _mm256_extracti128_si256::<1>(row);
                    store_eight(data, start + (i + 8) * stride, second);
                }
            }
        }
    }
    N
}

/// The 8 samples of `s` from `at`, each in 16 bits.
#[inline]
#[target_feature(enable = "avx2")]
fn load_eight<P: Pixel>(s: &[P], at: usize) -> __m128i {
    match P::samples(s) {
        Samples::Eight(s) => _mm_cvtepu8_epi16(load_quarter(s, at)),
        Samples::High(s) => load_half(s, at),
    }
}

/// Sets the 8 samples of `s` from `at` to `v`, each 0 to the largest sample.
#[inline]
#[target_feature(enable = "avx2")]
fn store_eight<P: Pixel>(s: &mut [P], at: usize, v: __m128i) {
    match P::samples_mut(s) {
        SamplesMut::Eight(s) => store_quarter(s, at, _mm_packus_epi16(v, v)),
        SamplesMut::High(s) => store_half(s, at, v),
    }
}

/// The `N` samples of `s` from `at`, 4, 8 or 16 of them, each in 16 bits,
/// then zeros.
#[inline]
#[target_feature(enable = "avx2")]
fn load_lines<P: Pixel, const N: usize>(s: &[P], at: usize) -> __m256i {
    match N {
        16 => load_samples(s, at),
        8 => _mm256_zextsi128_si256(load_eight(s, at)),
        _ => _mm256_zextsi128_si256(load_four(s, at)),
    }
}

/// Sets the `N` samples of `s` from `at`, 4, 8 or 16 of them, to the first
/// of `v`, each 0 to the largest sample.
#[inline]
#[target_feature(enable = "avx2")]
fn store_lines<P: Pixel, const N: usize>(s: &mut [P], at: usize, v: __m256i) {
    match N {
        16 => {
            if let Some(row) = s.get_mut(at..).and_then(|s| s.get_mut(..16)) {
                store_row(row, v);
            }
        }
        8 => store_eight(s, at, _mm256_castsi256_si128(v)),
        _ => store_four(s, at, _mm256_castsi256_si128(v)),
    }
}

/// Exchanges the rows and columns of 8 by 8 values in each half.
#[inline]
#[target_feature(enable = "avx2")]
fn transpose([a, b, c, d, e, f, g, h]: [__m256i; 8]) -> [__m256i; 8] {
    let pairs = |a, b| (_mm256_unpacklo_epi16(a, b), _mm256_unpackhi_epi16(a, b));
    let fours = |a, b| (_mm256_unpacklo_epi32(a, b), _mm256_unpackhi_epi32(a, b));
    let ((ab0, ab4), (cd0, cd4)) = (pairs(a, b), pairs(c, d));
    let ((ef0, ef4), (gh0, gh4)) = (pairs(e, f), pairs(g, h));
    let ((ad0, ad2), (ad4, ad6)) = (fours(ab0, cd0), fours(ab4, cd4));
    let ((eh0, eh2), (eh4, eh6)) = (fours(ef0, gh0), fours(ef4, gh4));
    [
        _mm256_unpacklo_epi64(ad0, eh0),
        _mm256_unpackhi_epi64(ad0, eh0),
        _mm256_unpacklo_epi64(ad2, eh2),
        _mm256_unpackhi_epi64(ad2, eh2),
        _mm256_unpacklo_epi64(ad4, eh4),
        _mm256_unpackhi_epi64(ad4, eh4),
        _mm256_unpacklo_epi64(ad6, eh6),
        _mm256_unpackhi_epi64(ad6, eh6),
    ]
}

#[inline]
#[target_feature(enable = "avx2")]
fn distance(a: __m256i, b: __m256i) -> __m256i {
    _mm256_abs_epi16(_mm256_sub_epi16(a, b))
}

/// `a` where `mask` is set, or else `b`.
#[inline]
#[target_feature(enable = "avx2")]
fn select(mask: __m256i, a: __m256i, b: __m256i) -> __m256i {
    _mm256_blendv_epi8(b, a, mask)
}

/// Whether `mask` is set in any line.
#[inline]
#[target_feature(enable = "avx2")]
fn any(mask: __m256i) -> bool {
    _mm256_testz_si256(mask, mask) == 0
}

/// The sample filtering process (section 7.14.6.1) on the first `N` lines;
/// whether it changed any.
#[inline]
#[target_feature(enable = "avx2")]
fn filter<const LEN: usize, const N: usize>(
    lines: &mut Lines,
    strength: Strength,
    bit_depth: BitDepth,
) -> bool {
    let [_, p6, p5, p4, p3, p2, p1, p0, q0, q1, q2, q3, q4, q5, q6, _] = *lines;
    let shift = bit_depth.bits() - 8;
    let threshold = |v: u8| _mm256_set1_epi16(i16::from(v) << shift);
    let max = |a, b| _mm256_max_epi16(a, b);

    let inner = max(distance(p1, p0), distance(q1, q0));
    let mut steps = inner;
    if LEN >= 6 {
        steps = max(steps, max(distance(p2, p1), distance(q2, q1)));
    }
    if LEN >= 8 {
        steps = max(steps, max(distance(p3, p2), distance(q3, q2)));
    }
    let across = distance(p0, q0);
    let across = _mm256_add_epi16(
        _mm256_add_epi16(across, across),
        _mm256_srli_epi16::<1>(distance(p1, q1)),
    );
    let off = _mm256_or_si256(
        _mm256_cmpgt_epi16(steps, threshold(strength.limit)),
        _mm256_cmpgt_epi16(across, threshold(strength.blimit)),
    );
    let on = _mm256_cmpeq_epi16(off, _mm256_setzero_si256());
    let on = match N {
        16 => on,
        8 => _mm256_zextsi128_si256(_mm256_castsi256_si128(on)),
        _ => _mm256_and_si256(on, _mm256_setr_epi64x(-1, 0, 0, 0)),
    };
    if !any(on) {
        return false;
    }

    let hev = _mm256_cmpgt_epi16(inner, threshold(strength.thresh));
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
        let rough = _mm256_cmpgt_epi16(far, threshold(1));
        let flat = _mm256_andnot_si256(rough, on);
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
                let flat2 = _mm256_andnot_si256(_mm256_cmpgt_epi16(far, threshold(1)), flat);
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
fn narrow(lines: &mut Lines, hev: __m256i, bit_depth: BitDepth) {
    let [.., p1, p0, q0, q1, _, _, _, _, _, _] = lines;
    let half = 1i16 << (bit_depth.bits() - 1);
    let offset = _mm256_set1_epi16(half);
    let (lowest, highest) = (_mm256_set1_epi16(-half), _mm256_set1_epi16(half - 1));
    let clamp = |v| _mm256_min_epi16(_mm256_max_epi16(v, lowest), highest);
    let signed = |v| _mm256_sub_epi16(v, offset);
    let (ps1, ps0, qs0, qs1) = (signed(*p1), signed(*p0), signed(*q0), signed(*q1));
    let base = _mm256_and_si256(hev, clamp(_mm256_sub_epi16(ps1, qs1)));
    let step = _mm256_sub_epi16(qs0, ps0);
    let step = _mm256_add_epi16(step, _mm256_add_epi16(step, step));
    let base = clamp(_mm256_add_epi16(base, step));
    let filter1 = _mm256_srai_epi16::<3>(clamp(_mm256_add_epi16(base, _mm256_set1_epi16(4))));
    let filter2 = _mm256_srai_epi16::<3>(clamp(_mm256_add_epi16(base, _mm256_set1_epi16(3))));
    let sample = |v| _mm256_add_epi16(clamp(v), offset);
    *q0 = sample(_mm256_sub_epi16(qs0, filter1));
    *p0 = sample(_mm256_add_epi16(ps0, filter2));
    let outer = _mm256_srai_epi16::<1>(_mm256_add_epi16(filter1, _mm256_set1_epi16(1)));
    let outer = _mm256_andnot_si256(hev, outer);
    *q1 = sample(_mm256_sub_epi16(qs1, outer));
    *p1 = sample(_mm256_add_epi16(ps1, outer));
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
    let zero = _mm256_setzero_si256();
    let (first, last) = (EDGE - N - 1, EDGE + N);
    let at = |k: usize| lines.get(k.clamp(first, last)).copied().unwrap_or(zero);
    let mut result = *lines;
    let mut all = _mm256_set1_epi16(1 << (SHIFT - 1));
    let start = EDGE - N;
    for k in 0..=2 * N {
        all = _mm256_add_epi16(all, at((start + k).saturating_sub(N)));
    }
    let mut i = start;
    while i < EDGE + N {
        let mut sum = _mm256_add_epi16(all, at(i));
        if N2 == 1 {
            sum = _mm256_add_epi16(sum, _mm256_add_epi16(at(i - 1), at(i + 1)));
        }
        if let Some(to) = result.get_mut(i) {
            *to = _mm256_srli_epi16::<SHIFT>(sum);
        }
        all = _mm256_sub_epi16(all, at(i.saturating_sub(N)));
        i += 1;
        all = _mm256_add_epi16(all, at(i + N));
    }
    result
}
