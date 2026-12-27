use super::Avx2;
use std::arch::x86_64::*;
use std::ops::Range;

/// One partition's search, as the probe kernel reads it.
#[derive(Clone, Copy)]
pub(crate) struct Probes<'a> {
    pub(crate) source: &'a [u8],
    pub(crate) source_stride: usize,
    pub(crate) planes: &'a [u8],
    pub(crate) stride: usize,
    pub(crate) shape: (usize, usize),
    pub(crate) starts: &'a [[Range<usize>; 2]; 16],
    pub(crate) origin: [i32; 2],
    pub(crate) last: [i32; 2],
    pub(crate) predictor: [i32; 2],
    /// The low bytes of ten rates, then from 16 on their high bytes.
    pub(crate) rates: [&'a [u8; 32]; 2],
    pub(crate) weight: f64,
}

impl Probes<'_> {
    /// The samples of a plane that a block's rows span, when every size is
    /// one the kernel reads.
    #[inline]
    fn extent(&self) -> Option<usize> {
        let (width, height) = self.shape;
        if !matches!(width, 4 | 8 | 16)
            || !(1..=16).contains(&height)
            || self.source_stride < width
            || self.stride < width
        {
            return None;
        }
        let extent = |stride: usize| (height - 1).checked_mul(stride)?.checked_add(width);
        if extent(self.source_stride)? > self.source.len() {
            return None;
        }
        extent(self.stride)
    }
}

impl Avx2 {
    #[inline]
    pub(crate) fn probe(self, at: &Probes<'_>, xs: [i32; 4], ys: [i32; 4]) -> Option<[u64; 4]> {
        let limit = at.planes.len().checked_sub(at.extent()?)?;
        unsafe {
            match at.shape.0 {
                4 => four::<4>(at, limit, xs, ys),
                8 => four::<8>(at, limit, xs, ys),
                _ => four::<16>(at, limit, xs, ys),
            }
        }
    }

    /// Scores the points of `batches`, given as columns and rows in steps
    /// from `origin`, ranks them into the best two and gives the best key.
    #[inline]
    pub(crate) fn ring(
        self,
        at: &Probes<'_>,
        origin: [i32; 2],
        step: i32,
        batches: &[[[i32; 4]; 2]],
        ranked: &mut [u64; 2],
    ) -> Option<u64> {
        let limit = at.planes.len().checked_sub(at.extent()?)?;
        unsafe {
            match at.shape.0 {
                4 => ring::<4>(at, limit, origin, step, batches, ranked),
                8 => ring::<8>(at, limit, origin, step, batches, ranked),
                _ => ring::<16>(at, limit, origin, step, batches, ranked),
            }
        }
    }
}

#[target_feature(enable = "avx2")]
unsafe fn four<const W: usize>(
    at: &Probes<'_>,
    limit: usize,
    xs: [i32; 4],
    ys: [i32; 4],
) -> Option<[u64; 4]> {
    let [xs, ys] = [xs, ys].map(|v| unsafe { _mm_loadu_si128(v.as_ptr().cast()) });
    let keys = unsafe { keys::<W>(at, limit, xs, ys) }?;
    let mut out = [0; 4];
    unsafe { _mm256_storeu_si256(out.as_mut_ptr().cast(), keys) };
    Some(out)
}

#[target_feature(enable = "avx2")]
unsafe fn ring<const W: usize>(
    at: &Probes<'_>,
    limit: usize,
    [x, y]: [i32; 2],
    step: i32,
    batches: &[[[i32; 4]; 2]],
    ranked: &mut [u64; 2],
) -> Option<u64> {
    let step = _mm_set1_epi32(step);
    let [x, y] = [x, y].map(|v| _mm_set1_epi32(v));
    let [mut first, mut second] = *ranked;
    let mut most = 0;
    for [columns, rows] in batches {
        let columns = unsafe { _mm_loadu_si128(columns.as_ptr().cast()) };
        let rows = unsafe { _mm_loadu_si128(rows.as_ptr().cast()) };
        let xs = _mm_add_epi32(x, _mm_mullo_epi32(columns, step));
        let ys = _mm_add_epi32(y, _mm_mullo_epi32(rows, step));
        let keys = unsafe { keys::<W>(at, limit, xs, ys) }?;
        let mut out = [0u64; 4];
        unsafe { _mm256_storeu_si256(out.as_mut_ptr().cast(), keys) };
        for key in out {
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

/// The smallest double above 1 / 11585. The product of an integer below 2^51
/// with it, rounded down, is the integer's quotient by 11585.
const RECIPROCAL: f64 = f64::from_bits((1.0f64 / 11585.0).to_bits() + 1);

/// The rate in 1/256 bit of one component of four vector differences.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn rate(row: &[u8; 32], difference: __m128i) -> __m128i {
    let nine = _mm_set1_epi32(9);
    let magnitude = _mm_abs_epi32(difference);
    let at = _mm_min_epi32(magnitude, nine);
    let low = unsafe { _mm_loadu_si128(row.as_ptr().cast()) };
    let high = unsafe { _mm_loadu_si128(row.as_ptr().add(16).cast()) };
    let index = _mm_or_si128(at, _mm_set1_epi32(0x8080_8000u32 as i32));
    let prefix = _mm_or_si128(
        _mm_shuffle_epi8(low, index),
        _mm_slli_epi32::<8>(_mm_shuffle_epi8(high, index)),
    );
    // Two bypass bins for each doubling of the suffix's range, from the
    // exponent of the float.
    let suffix = _mm_add_epi32(_mm_sub_epi32(magnitude, at), _mm_set1_epi32(8));
    let exponent = _mm_srli_epi32::<23>(_mm_castps_si128(_mm_cvtepi32_ps(suffix)));
    let doublings = _mm_sub_epi32(exponent, _mm_set1_epi32(130));
    _mm_add_epi32(prefix, _mm_slli_epi32::<9>(doublings))
}

#[inline]
#[target_feature(enable = "avx2")]
unsafe fn keys<const W: usize>(
    at: &Probes<'_>,
    limit: usize,
    xs: __m128i,
    ys: __m128i,
) -> Option<__m256i> {
    let zero = _mm_setzero_si128();
    // Positions, clamped, in one plane.
    let clamp = |v: __m128i, origin: i32, last: i32| {
        let v = _mm_add_epi32(_mm_srai_epi32::<2>(v), _mm_set1_epi32(origin));
        _mm_min_epi32(_mm_max_epi32(v, zero), _mm_set1_epi32(last))
    };
    let column = clamp(xs, at.origin[0], at.last[0]);
    let row = clamp(ys, at.origin[1], at.last[1]);
    let offset = _mm_add_epi32(
        _mm_mullo_epi32(row, _mm_set1_epi32(at.stride as i32)),
        column,
    );
    let three = _mm_set1_epi32(3);
    let phase = _mm_or_si128(
        _mm_and_si128(xs, three),
        _mm_slli_epi32::<2>(_mm_and_si128(ys, three)),
    );
    let mut offsets = [0u32; 4];
    let mut phases = [0u32; 4];
    unsafe { _mm_storeu_si128(offsets.as_mut_ptr().cast(), offset) };
    unsafe { _mm_storeu_si128(phases.as_mut_ptr().cast(), phase) };
    let mut a = [0usize; 4];
    let mut b = [0usize; 4];
    let mut most = 0;
    let mut averaged = false;
    for k in 0..4 {
        let [p, q] = &at.starts[(phases[k] & 15) as usize];
        a[k] = p.start + offsets[k] as usize;
        b[k] = q.start + offsets[k] as usize;
        most = most.max(a[k]).max(b[k]);
        averaged |= p.start != q.start;
    }
    if most > limit {
        return None;
    }
    let sads = unsafe {
        if averaged {
            sads::<W, true>(at, a, b)
        } else {
            sads::<W, false>(at, a, b)
        }
    };

    let dx = _mm_sub_epi32(xs, _mm_set1_epi32(at.predictor[0]));
    let dy = _mm_sub_epi32(ys, _mm_set1_epi32(at.predictor[1]));
    let bits = unsafe { _mm_add_epi32(rate(at.rates[0], dx), rate(at.rates[1], dy)) };
    let weighed = _mm256_add_pd(
        _mm256_mul_pd(_mm256_cvtepi32_pd(bits), _mm256_set1_pd(at.weight)),
        _mm256_set1_pd(5792.0),
    );
    let cost = _mm256_cvttpd_epi32(_mm256_mul_pd(weighed, _mm256_set1_pd(RECIPROCAL)));
    let score = _mm_add_epi32(cost, sads);

    let ux = _mm_add_epi32(xs, _mm_set1_epi32(8192));
    let uy = _mm_add_epi32(ys, _mm_set1_epi32(2048));
    let outside = _mm_or_si128(_mm_srli_epi32::<14>(ux), _mm_srli_epi32::<12>(uy));
    let valid = _mm_cmpeq_epi32(outside, zero);
    // A score or a rate past its field, in a valid lane.
    let past = _mm_or_si128(
        _mm_cmpgt_epi32(score, _mm_set1_epi32((1 << 19) - 2)),
        _mm_cmpgt_epi32(bits, _mm_set1_epi32((1 << 19) - 1)),
    );
    if _mm_testz_si128(past, valid) == 0 {
        return None;
    }
    let vector = _mm_or_si128(_mm_slli_epi32::<12>(ux), uy);
    let wide = _mm256_or_si256(
        _mm256_slli_epi64::<45>(_mm256_cvtepu32_epi64(score)),
        _mm256_or_si256(
            _mm256_slli_epi64::<26>(_mm256_cvtepu32_epi64(bits)),
            _mm256_cvtepu32_epi64(vector),
        ),
    );
    Some(_mm256_andnot_si256(wide, _mm256_cvtepi32_epi64(valid)))
}

#[inline]
#[target_feature(enable = "avx2")]
unsafe fn sads<const W: usize, const AVERAGED: bool>(
    at: &Probes<'_>,
    a: [usize; 4],
    b: [usize; 4],
) -> __m128i {
    let planes = at.planes.as_ptr();
    let source = at.source.as_ptr();
    let (stride, height) = (at.stride, at.shape.1);
    let mut sums = [_mm_setzero_si128(); 4];
    let mut y = 0;
    while y < height {
        let paired = W < 16 && y + 1 < height;
        let s = unsafe {
            super::rows(
                source.add(y * at.source_stride),
                at.source_stride,
                W,
                paired,
            )
        };
        for k in 0..4 {
            let mut v = unsafe { super::rows(planes.add(a[k] + y * stride), stride, W, paired) };
            if AVERAGED {
                let w = unsafe { super::rows(planes.add(b[k] + y * stride), stride, W, paired) };
                v = _mm_avg_epu8(v, w);
            }
            sums[k] = _mm_add_epi64(sums[k], _mm_sad_epu8(s, v));
        }
        y += 1 + usize::from(paired);
    }
    let [p, q, r, s] = sums;
    let low = _mm_add_epi64(_mm_unpacklo_epi64(p, q), _mm_unpackhi_epi64(p, q));
    let high = _mm_add_epi64(_mm_unpacklo_epi64(r, s), _mm_unpackhi_epi64(r, s));
    _mm_castps_si128(_mm_shuffle_ps::<0b10_00_10_00>(
        _mm_castsi128_ps(low),
        _mm_castsi128_ps(high),
    ))
}
