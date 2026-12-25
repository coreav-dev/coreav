use super::{Avx2, load, store};
use crate::{BitDepth, EdgeAxis, EdgeSegment, Error, Sample, filter::check_run};
use core::arch::x86_64::*;

#[test]
fn detected_vector_deblocking_matches_scalar() -> Result<(), Error> {
    use crate::filter::{deblock_chroma_run_scalar, deblock_luma_run_scalar};
    let Some(avx2) = Avx2::detect() else {
        assert!(!std::is_x86_feature_detected!("avx2"));
        return Ok(());
    };
    let depth = BitDepth::new(8)?;
    let edge = [
        [100u16, 100, 100, 100, 104, 104, 104, 104],
        [103, 103, 103, 103, 108, 108, 108, 108],
        [98, 98, 98, 98, 107, 107, 107, 107],
        [105, 105, 105, 105, 113, 113, 113, 113],
    ];
    let segment = EdgeSegment::luma(depth, 32, [0; 2], crate::BoundaryStrength::Two, [false; 2])?;
    let (mut vector, mut scalar) = (edge, edge);
    let axis = EdgeAxis::Vertical;
    let changed = avx2.deblock_luma(depth, vector.as_flattened_mut(), 8, axis, &[segment])?;
    assert_eq!(
        changed,
        deblock_luma_run_scalar(depth, scalar.as_flattened_mut(), 8, axis, &[segment])?
    );
    assert_ne!(vector, edge);
    assert_eq!(vector, scalar);
    let chroma = edge.map(|line| [line[2], line[3], line[4], line[5]]);
    let segment = EdgeSegment::chroma(depth, 32, 0, [false; 2])?;
    let (mut vector, mut scalar) = (chroma, chroma);
    let changed = avx2.deblock_chroma(depth, vector.as_flattened_mut(), 4, axis, &[segment])?;
    assert_eq!(
        changed,
        deblock_chroma_run_scalar(depth, scalar.as_flattened_mut(), 4, axis, &[segment])?
    );
    assert_ne!(vector, chroma);
    assert_eq!(vector, scalar);
    Ok(())
}

impl Avx2 {
    pub(crate) fn deblock_luma<S: Sample>(
        self,
        depth: BitDepth,
        samples: &mut [S],
        stride: usize,
        axis: EdgeAxis,
        segments: &[EdgeSegment],
    ) -> Result<[u64; 3], Error> {
        check_run(samples.len(), stride, axis, 8, segments.len())?;
        let samples = samples.as_mut_ptr();
        match axis {
            EdgeAxis::Vertical => unsafe { luma::<S, true>(depth, samples, stride, segments) },
            EdgeAxis::Horizontal => unsafe { luma::<S, false>(depth, samples, stride, segments) },
        }
    }

    pub(crate) fn deblock_chroma<S: Sample>(
        self,
        depth: BitDepth,
        samples: &mut [S],
        stride: usize,
        axis: EdgeAxis,
        segments: &[EdgeSegment],
    ) -> Result<u64, Error> {
        check_run(samples.len(), stride, axis, 4, segments.len())?;
        let samples = samples.as_mut_ptr();
        match axis {
            EdgeAxis::Vertical => unsafe { chroma::<S, true>(depth, samples, stride, segments) },
            EdgeAxis::Horizontal => unsafe { chroma::<S, false>(depth, samples, stride, segments) },
        }
    }
}

/// One or two segments. Each 128-bit lane of a sample vector holds one segment: four
/// P-side lines, then the four Q-side lines at the same distance from the boundary.
struct Pair {
    segments: [EdgeSegment; 2],
    both: bool,
}

impl Pair {
    #[inline]
    fn new(segments: &[EdgeSegment]) -> Option<Self> {
        let (segments, both) = match *segments {
            [first, second] => ([first, second], true),
            [first] => ([first, EdgeSegment::SKIP], false),
            _ => return None,
        };
        (segments[0].active() || segments[1].active()).then_some(Self { segments, both })
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn lanes(&self, value: impl Fn(EdgeSegment) -> i16) -> __m256i {
        _mm256_set_m128i(
            _mm_set1_epi16(value(self.segments[1])),
            _mm_set1_epi16(value(self.segments[0])),
        )
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn protected(&self) -> __m256i {
        let [[p0, q0], [p1, q1]] = self.segments.map(|segment| segment.protected);
        _mm256_set_epi64x(
            -i64::from(q1),
            -i64::from(p1),
            -i64::from(q0),
            -i64::from(p0),
        )
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn swap(value: __m256i) -> __m256i {
    _mm256_shuffle_epi32::<0x4e>(value)
}

#[inline]
#[target_feature(enable = "avx2")]
fn first_line(value: __m256i) -> __m256i {
    _mm256_shufflehi_epi16::<0>(_mm256_shufflelo_epi16::<0>(value))
}

#[inline]
#[target_feature(enable = "avx2")]
fn last_line(value: __m256i) -> __m256i {
    _mm256_shufflehi_epi16::<0xff>(_mm256_shufflelo_epi16::<0xff>(value))
}

#[inline]
#[target_feature(enable = "avx2")]
fn clamp(value: __m256i, low: __m256i, high: __m256i) -> __m256i {
    _mm256_min_epi16(_mm256_max_epi16(value, low), high)
}

#[inline]
#[target_feature(enable = "avx2")]
fn around(value: __m256i, center: __m256i, radius: __m256i) -> __m256i {
    clamp(
        value,
        _mm256_sub_epi16(center, radius),
        _mm256_add_epi16(center, radius),
    )
}

/// Reads one line of both segments: eight samples each, or only the first segment's.
#[target_feature(enable = "avx2")]
unsafe fn load_line<S: Sample>(source: *const S, both: bool) -> __m256i {
    if both {
        unsafe { load::<S, 16>(source) }
    } else {
        _mm256_zextsi128_si256(_mm256_castsi256_si128(unsafe { load::<S, 8>(source) }))
    }
}

#[target_feature(enable = "avx2")]
unsafe fn store_line<S: Sample>(output: *mut S, both: bool, value: __m256i) {
    if both {
        unsafe { store::<S, 16>(output, value) }
    } else {
        unsafe { store::<S, 8>(output, value) }
    }
}

/// Reads the P and Q rows at one distance from a horizontal boundary into folded lanes.
#[target_feature(enable = "avx2")]
unsafe fn load_sides<S: Sample>(p: *const S, q: *const S, both: bool) -> __m256i {
    let [p, q] = [p, q].map(|row| {
        _mm256_castsi256_si128(if both {
            unsafe { load::<S, 8>(row) }
        } else {
            unsafe { load::<S, 4>(row) }
        })
    });
    _mm256_permute4x64_epi64::<0xd8>(_mm256_set_m128i(q, p))
}

#[target_feature(enable = "avx2")]
unsafe fn store_sides<S: Sample>(p: *mut S, q: *mut S, both: bool, value: __m256i) {
    let rows = _mm256_permute4x64_epi64::<0xd8>(value);
    let sides = [
        (p, rows),
        (
            q,
            _mm256_castsi128_si256(_mm256_extracti128_si256::<1>(rows)),
        ),
    ];
    for (row, value) in sides {
        if both {
            unsafe { store::<S, 8>(row, value) };
        } else {
            unsafe { store::<S, 4>(row, value) };
        }
    }
}

/// Counts the lanes that differ in any of `count` vector pairs, per 128-bit lane.
#[target_feature(enable = "avx2")]
fn differences<const N: usize>(before: [__m256i; N], after: [__m256i; N]) -> [u64; 2] {
    let mut same = _mm256_set1_epi16(N as i16);
    for (before, after) in before.into_iter().zip(after) {
        same = _mm256_add_epi16(same, _mm256_cmpeq_epi16(before, after));
    }
    let halves = _mm256_sad_epu8(same, _mm256_setzero_si256());
    let lanes = _mm256_add_epi64(halves, swap(halves));
    [
        _mm256_extract_epi64::<0>(lanes) as u64,
        _mm256_extract_epi64::<2>(lanes) as u64,
    ]
}

/// True when an active segment holds a sample above `maximum`.
#[inline]
#[target_feature(enable = "avx2")]
fn rejects<const N: usize>(samples: [__m256i; N], active: __m256i, maximum: __m256i) -> bool {
    let mut seen = _mm256_setzero_si256();
    for sample in samples {
        seen = _mm256_or_si256(seen, sample);
    }
    _mm256_testc_si256(maximum, _mm256_and_si256(seen, active)) == 0
}

#[target_feature(enable = "avx2")]
unsafe fn luma<S: Sample, const VERTICAL: bool>(
    depth: BitDepth,
    samples: *mut S,
    stride: usize,
    segments: &[EdgeSegment],
) -> Result<[u64; 3], Error> {
    let maximum = _mm256_set1_epi16(depth.max_sample() as i16);
    let mut changed = [0; 3];
    for (index, chunk) in segments.chunks(2).enumerate() {
        let Some(pair) = Pair::new(chunk) else {
            continue;
        };
        let at = unsafe { samples.add(index * if VERTICAL { 16 } else { 8 }) };
        let before = if VERTICAL {
            let rows: [__m256i; 4] =
                core::array::from_fn(|line| unsafe { load_line(at.add(line * stride), pair.both) });
            let a = _mm256_unpacklo_epi16(rows[0], rows[1]);
            let b = _mm256_unpacklo_epi16(rows[2], rows[3]);
            let c = _mm256_unpackhi_epi16(rows[0], rows[1]);
            let d = _mm256_unpackhi_epi16(rows[2], rows[3]);
            let p32 = _mm256_unpacklo_epi32(a, b);
            let p10 = _mm256_unpackhi_epi32(a, b);
            let q01 = _mm256_unpacklo_epi32(c, d);
            let q23 = _mm256_unpackhi_epi32(c, d);
            [
                _mm256_blend_epi32::<0xcc>(p32, q23),
                _mm256_alignr_epi8::<8>(q23, p32),
                _mm256_blend_epi32::<0xcc>(p10, q01),
                _mm256_alignr_epi8::<8>(q01, p10),
            ]
        } else {
            core::array::from_fn(|tap| unsafe {
                load_sides(at.add(tap * stride), at.add((7 - tap) * stride), pair.both)
            })
        };
        let tc = pair.lanes(|segment| segment.tc);
        let active = _mm256_cmpgt_epi16(tc, _mm256_setzero_si256());
        if cfg!(debug_assertions) && rejects(before, active, maximum) {
            return Err(Error::Sample);
        }
        let beta = pair.lanes(|segment| segment.beta);
        let writable = _mm256_andnot_si256(pair.protected(), active);
        let Some(after) = luma_lanes(before, beta, tc, writable, maximum) else {
            continue;
        };
        if VERTICAL {
            let p32 = _mm256_unpacklo_epi64(before[0], after[0]);
            let p10 = _mm256_unpacklo_epi64(after[1], after[2]);
            let q01 = _mm256_unpackhi_epi64(after[2], after[1]);
            let q23 = _mm256_unpackhi_epi64(after[0], before[0]);
            let a = _mm256_unpacklo_epi16(p32, p10);
            let b = _mm256_unpackhi_epi16(p32, p10);
            let c = _mm256_unpacklo_epi16(q01, q23);
            let d = _mm256_unpackhi_epi16(q01, q23);
            let p01 = _mm256_unpacklo_epi16(a, b);
            let p23 = _mm256_unpackhi_epi16(a, b);
            let q01 = _mm256_unpacklo_epi16(c, d);
            let q23 = _mm256_unpackhi_epi16(c, d);
            let rows = [
                _mm256_unpacklo_epi64(p01, q01),
                _mm256_unpackhi_epi64(p01, q01),
                _mm256_unpacklo_epi64(p23, q23),
                _mm256_unpackhi_epi64(p23, q23),
            ];
            for (line, row) in rows.into_iter().enumerate() {
                unsafe { store_line(at.add(line * stride), pair.both, row) };
            }
        } else {
            for (tap, value) in after.into_iter().enumerate() {
                unsafe {
                    store_sides(
                        at.add((tap + 1) * stride),
                        at.add((6 - tap) * stride),
                        pair.both,
                        value,
                    );
                }
            }
        }
        if cfg!(debug_assertions) {
            let counts = differences([before[1], before[2], before[3]], after);
            for (segment, count) in pair.segments.into_iter().zip(counts) {
                if let Some(total) = changed.get_mut(usize::from(segment.strength.value())) {
                    *total += count;
                }
            }
        }
    }
    Ok(changed)
}

/// Filters distances 3, 2, 1 and 0 from the boundary; returns new distances 2, 1 and 0,
/// or nothing when no segment passes its activity threshold.
#[inline]
#[target_feature(enable = "avx2")]
fn luma_lanes(
    [far, outer, inner, center]: [__m256i; 4],
    beta: __m256i,
    tc: __m256i,
    writable: __m256i,
    maximum: __m256i,
) -> Option<[__m256i; 3]> {
    let zero = _mm256_setzero_si256();
    let curvature = _mm256_abs_epi16(_mm256_sub_epi16(
        _mm256_add_epi16(outer, center),
        _mm256_slli_epi16::<1>(inner),
    ));
    let side = _mm256_add_epi16(first_line(curvature), last_line(curvature));
    let filtered = _mm256_cmpgt_epi16(beta, _mm256_add_epi16(side, swap(side)));
    if _mm256_testz_si256(filtered, filtered) == 1 {
        return None;
    }
    let across = swap(center);
    let across_inner = swap(inner);
    let line = _mm256_slli_epi16::<1>(_mm256_add_epi16(curvature, swap(curvature)));
    let flat = _mm256_abs_epi16(_mm256_sub_epi16(far, center));
    let flat = _mm256_add_epi16(flat, swap(flat));
    let step = _mm256_abs_epi16(_mm256_sub_epi16(across, center));
    let five = _mm256_add_epi16(_mm256_slli_epi16::<2>(tc), tc);
    let strong = _mm256_and_si256(
        _mm256_and_si256(
            _mm256_cmpgt_epi16(_mm256_srai_epi16::<2>(beta), line),
            _mm256_cmpgt_epi16(_mm256_srai_epi16::<3>(beta), flat),
        ),
        _mm256_cmpgt_epi16(
            _mm256_srai_epi16::<1>(_mm256_add_epi16(five, _mm256_set1_epi16(1))),
            step,
        ),
    );
    let strong = _mm256_and_si256(
        _mm256_and_si256(first_line(strong), last_line(strong)),
        filtered,
    );

    let primary = _mm256_sub_epi16(across, center);
    let neighbour = _mm256_sub_epi16(across_inner, inner);
    let numerator = _mm256_sub_epi16(
        _mm256_add_epi16(_mm256_slli_epi16::<3>(primary), primary),
        _mm256_add_epi16(_mm256_slli_epi16::<1>(neighbour), neighbour),
    );
    let delta = _mm256_srai_epi16::<4>(_mm256_add_epi16(numerator, _mm256_set1_epi16(8)));
    let eligible = _mm256_cmpgt_epi16(_mm256_slli_epi16::<1>(five), _mm256_abs_epi16(delta));
    let eligible = _mm256_unpacklo_epi64(eligible, eligible);
    let delta = clamp(delta, _mm256_sub_epi16(zero, tc), tc);
    let delta = _mm256_unpacklo_epi64(delta, _mm256_sub_epi16(zero, delta));
    let delta = _mm256_and_si256(delta, eligible);
    let secondary = _mm256_cmpgt_epi16(
        _mm256_srai_epi16::<3>(_mm256_add_epi16(beta, _mm256_srai_epi16::<1>(beta))),
        side,
    );
    let average = _mm256_avg_epu16(outer, center);
    let correction =
        _mm256_srai_epi16::<1>(_mm256_add_epi16(_mm256_sub_epi16(average, inner), delta));
    let half = _mm256_srai_epi16::<1>(tc);
    let correction = clamp(correction, _mm256_sub_epi16(zero, half), half);
    let correction = _mm256_and_si256(correction, _mm256_and_si256(secondary, eligible));
    let mut result = [
        outer,
        clamp(_mm256_add_epi16(inner, correction), zero, maximum),
        clamp(_mm256_add_epi16(center, delta), zero, maximum),
    ];
    if _mm256_testz_si256(strong, strong) == 0 {
        let radius = _mm256_slli_epi16::<1>(tc);
        let pair = _mm256_add_epi16(center, across);
        let triple = _mm256_add_epi16(inner, pair);
        let outer_sum = _mm256_add_epi16(
            _mm256_add_epi16(
                _mm256_slli_epi16::<1>(_mm256_add_epi16(far, outer)),
                _mm256_add_epi16(outer, triple),
            ),
            _mm256_set1_epi16(4),
        );
        let inner_sum = _mm256_add_epi16(_mm256_add_epi16(outer, triple), _mm256_set1_epi16(2));
        let center_sum = _mm256_add_epi16(
            _mm256_add_epi16(
                _mm256_add_epi16(outer, across_inner),
                _mm256_slli_epi16::<1>(triple),
            ),
            _mm256_set1_epi16(4),
        );
        let values = [
            around(_mm256_srli_epi16::<3>(outer_sum), outer, radius),
            around(_mm256_srli_epi16::<2>(inner_sum), inner, radius),
            around(_mm256_srli_epi16::<3>(center_sum), center, radius),
        ];
        for (result, value) in result.iter_mut().zip(values) {
            *result = _mm256_blendv_epi8(*result, value, strong);
        }
    }
    let write = _mm256_and_si256(writable, filtered);
    Some([
        _mm256_blendv_epi8(outer, result[0], write),
        _mm256_blendv_epi8(inner, result[1], write),
        _mm256_blendv_epi8(center, result[2], write),
    ])
}

#[target_feature(enable = "avx2")]
unsafe fn chroma<S: Sample, const VERTICAL: bool>(
    depth: BitDepth,
    samples: *mut S,
    stride: usize,
    segments: &[EdgeSegment],
) -> Result<u64, Error> {
    let zero = _mm256_setzero_si256();
    let maximum = _mm256_set1_epi16(depth.max_sample() as i16);
    let mut changed = 0;
    for (index, chunk) in segments.chunks(2).enumerate() {
        let Some(pair) = Pair::new(chunk) else {
            continue;
        };
        let at = unsafe { samples.add(index * if VERTICAL { 16 } else { 8 }) };
        let [far, center] = if VERTICAL {
            let rows: [__m256i; 4] = core::array::from_fn(|line| {
                let row = unsafe { at.add(line * stride) };
                let first = unsafe { load::<S, 4>(row) };
                let second = if pair.both {
                    _mm256_castsi256_si128(unsafe { load::<S, 4>(row.add(8)) })
                } else {
                    _mm_setzero_si128()
                };
                _mm256_inserti128_si256::<1>(first, second)
            });
            let a = _mm256_unpacklo_epi16(rows[0], rows[1]);
            let b = _mm256_unpacklo_epi16(rows[2], rows[3]);
            let p10 = _mm256_unpacklo_epi32(a, b);
            let q01 = _mm256_unpackhi_epi32(a, b);
            [
                _mm256_blend_epi32::<0xcc>(p10, q01),
                _mm256_alignr_epi8::<8>(q01, p10),
            ]
        } else {
            core::array::from_fn(|tap| unsafe {
                load_sides(at.add(tap * stride), at.add((3 - tap) * stride), pair.both)
            })
        };
        let tc = pair.lanes(|segment| segment.tc);
        let active = _mm256_cmpgt_epi16(tc, zero);
        if cfg!(debug_assertions) && rejects([far, center], active, maximum) {
            return Err(Error::Sample);
        }
        let numerator = _mm256_add_epi16(
            _mm256_slli_epi16::<2>(_mm256_sub_epi16(swap(center), center)),
            _mm256_sub_epi16(far, swap(far)),
        );
        let delta = _mm256_srai_epi16::<3>(_mm256_add_epi16(numerator, _mm256_set1_epi16(4)));
        let delta = clamp(delta, _mm256_sub_epi16(zero, tc), tc);
        let delta = _mm256_unpacklo_epi64(delta, _mm256_sub_epi16(zero, delta));
        let value = _mm256_blendv_epi8(
            center,
            clamp(_mm256_add_epi16(center, delta), zero, maximum),
            _mm256_andnot_si256(pair.protected(), active),
        );
        if VERTICAL {
            let p10 = _mm256_unpacklo_epi64(far, value);
            let q01 = _mm256_unpackhi_epi64(value, far);
            let a = _mm256_unpacklo_epi16(p10, q01);
            let b = _mm256_unpackhi_epi16(p10, q01);
            let first = _mm256_unpacklo_epi16(a, b);
            let last = _mm256_unpackhi_epi16(a, b);
            let rows = [first, swap(first), last, swap(last)];
            for (line, row) in rows.into_iter().enumerate() {
                let output = unsafe { at.add(line * stride) };
                unsafe { store::<S, 4>(output, row) };
                if pair.both {
                    let second = _mm256_extracti128_si256::<1>(row);
                    let second = _mm256_castsi128_si256(second);
                    unsafe { store::<S, 4>(output.add(8), second) };
                }
            }
        } else {
            unsafe { store_sides(at.add(stride), at.add(2 * stride), pair.both, value) };
        }
        if cfg!(debug_assertions) {
            let [first, second] = differences([center], [value]);
            changed += first + second;
        }
    }
    Ok(changed)
}
