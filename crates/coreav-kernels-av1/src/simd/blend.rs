//! The writes of inter predictions into the frame: single, compound and
//! inter-intra ones (sections 7.11.3.1 and 7.11.3.14), the difference
//! weight mask (section 7.11.3.12) and overlap blending (section
//! 7.11.3.10).

use core::arch::x86_64::*;

use super::{Avx2, copy, load, load_row, store_row};
use crate::{BitDepth, Blend, Mask, Pixel, PlaneMut};

/// The columns written at once.
const LANES: usize = 16;

/// A block of a plane: its first column and row, then its width and height.
type Region = ((usize, usize), (usize, usize));

/// Predictions held as rows `stride` apart.
#[derive(Clone, Copy)]
struct Pred<'a> {
    data: &'a [i32],
    stride: usize,
}

impl Avx2 {
    /// [`crate::write_prediction`] of a block the caller checked.
    pub(crate) fn write_prediction<P: Pixel>(
        self,
        plane: &mut PlaneMut<'_, P>,
        region: Region,
        data: &[i32],
        stride: usize,
        bit_depth: BitDepth,
    ) {
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe { write(plane, region, Pred { data, stride }, bit_depth) }
    }

    /// [`crate::write_compound`] of a block the caller checked, with the
    /// `InterPostRound` `post`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn write_compound<P: Pixel>(
        self,
        plane: &mut PlaneMut<'_, P>,
        region: Region,
        preds: [&[i32]; 2],
        stride: usize,
        blend: Blend<'_>,
        post: u32,
        bit_depth: BitDepth,
    ) {
        let preds = preds.map(|data| Pred { data, stride });
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe { compound(plane, region, preds, blend, post, bit_depth) }
    }

    /// [`crate::write_inter_intra`] of a block the caller checked: its
    /// `InterPostRound` is 0 at every depth.
    pub(crate) fn write_inter_intra<P: Pixel>(
        self,
        plane: &mut PlaneMut<'_, P>,
        region: Region,
        data: &[i32],
        stride: usize,
        mask: &Mask<'_>,
        bit_depth: BitDepth,
    ) {
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe { inter_intra(plane, region, Pred { data, stride }, mask, bit_depth) }
    }

    /// [`crate::overlap_blend`] of a block the caller checked.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn overlap_blend<P: Pixel>(
        self,
        plane: &mut PlaneMut<'_, P>,
        region: Region,
        data: &[i32],
        stride: usize,
        mask: &[u8],
        from_left: bool,
        bit_depth: BitDepth,
    ) {
        let pred = Pred { data, stride };
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe { overlap(plane, region, pred, mask, from_left, bit_depth) }
    }

    /// [`crate::difference_weight_mask`] of predictions the caller checked,
    /// whose differences are rounded by `shift`.
    pub(crate) fn difference_weight_mask(
        self,
        preds: [&[i32]; 2],
        (w, h): (usize, usize),
        stride: usize,
        inverse: bool,
        shift: u32,
        mask: &mut [u8],
    ) {
        let preds = preds.map(|data| Pred { data, stride });
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe { difference_weights(preds, (w, h), inverse, shift, mask) }
    }
}

impl Pred<'_> {
    /// The first `n`, or 16, values of row `y` from column `x`; zeros after
    /// them.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn load(&self, y: usize, x: usize, n: usize) -> [__m256i; 2] {
        let at = y * self.stride + x;
        if n >= LANES {
            return [load(self.data, at), load(self.data, at + 8)];
        }
        if n == 8 {
            return [load(self.data, at), _mm256_setzero_si256()];
        }
        let mut row = [0; LANES];
        copy(&mut row, self.data.get(at..at + n).unwrap_or_default());
        [load(&row, 0), load(&row, 8)]
    }
}

/// The 16 values of two vectors in 16 bits, those out of range saturated.
#[inline]
#[target_feature(enable = "avx2")]
fn narrow([low, high]: [__m256i; 2]) -> __m256i {
    _mm256_permute4x64_epi64::<0b11_01_10_00>(_mm256_packs_epi32(low, high))
}

/// `Clip1( v )` with `max` the largest sample.
#[inline]
#[target_feature(enable = "avx2")]
fn clip(v: __m256i, max: __m256i) -> __m256i {
    _mm256_min_epi16(_mm256_max_epi16(v, _mm256_setzero_si256()), max)
}

#[inline]
#[target_feature(enable = "avx2")]
fn largest(bit_depth: BitDepth) -> __m256i {
    _mm256_set1_epi16(bit_depth.max() as i16)
}

/// `Round2( m * a + ( 64 - m ) * b, 6 )` of 16 samples with weights `m`.
#[inline]
#[target_feature(enable = "avx2")]
fn blend64(a: __m256i, b: __m256i, m: __m256i) -> __m256i {
    let rest = _mm256_sub_epi16(_mm256_set1_epi16(64), m);
    let round = _mm256_set1_epi32(32);
    let half = |samples, weights| {
        let sum = _mm256_madd_epi16(samples, weights);
        _mm256_srai_epi32::<6>(_mm256_add_epi32(sum, round))
    };
    _mm256_packs_epi32(
        half(_mm256_unpacklo_epi16(a, b), _mm256_unpacklo_epi16(m, rest)),
        half(_mm256_unpackhi_epi16(a, b), _mm256_unpackhi_epi16(m, rest)),
    )
}

/// The up to 32 bytes of `s`, then zeros.
#[inline]
#[target_feature(enable = "avx2")]
fn load_bytes(s: &[u8]) -> __m256i {
    if s.len() >= 32 {
        return load(s, 0);
    }
    let mut row = [0; 32];
    copy(&mut row, s);
    load(&row, 0)
}

/// `m` of the mask blend process at the `n` columns from `x` of row `y`.
#[inline]
#[target_feature(enable = "avx2")]
fn weights(mask: &Mask<'_>, y: usize, x: usize, n: usize) -> __m256i {
    let row = |y: usize, x: usize, n: usize| {
        let at = y * mask.stride + x;
        mask.weights.get(at..at + n).unwrap_or_default()
    };
    if !mask.sub_x {
        return load_row(row(y, x, n));
    }
    let ones = _mm256_set1_epi8(1);
    let pairs = |y: usize| _mm256_maddubs_epi16(load_bytes(row(y, 2 * x, 2 * n)), ones);
    if mask.sub_y {
        let sum = _mm256_add_epi16(pairs(2 * y), pairs(2 * y + 1));
        _mm256_srli_epi16::<2>(_mm256_add_epi16(sum, _mm256_set1_epi16(2)))
    } else {
        _mm256_srli_epi16::<1>(_mm256_add_epi16(pairs(y), _mm256_set1_epi16(1)))
    }
}

#[target_feature(enable = "avx2")]
fn write<P: Pixel>(
    plane: &mut PlaneMut<'_, P>,
    ((x, y), (w, h)): Region,
    pred: Pred<'_>,
    bit_depth: BitDepth,
) {
    let max = largest(bit_depth);
    for i in 0..h {
        for (k, to) in plane.row_mut(x, y + i, w).chunks_mut(LANES).enumerate() {
            let v = narrow(pred.load(i, k * LANES, to.len()));
            store_row(to, clip(v, max));
        }
    }
}

#[target_feature(enable = "avx2")]
fn compound<P: Pixel>(
    plane: &mut PlaneMut<'_, P>,
    ((x, y), (w, h)): Region,
    preds: [Pred<'_>; 2],
    blend: Blend<'_>,
    post: u32,
    bit_depth: BitDepth,
) {
    let max = largest(bit_depth);
    let shift = post
        + match blend {
            Blend::Average => 1,
            Blend::Distance { .. } => 4,
            Blend::Mask(_) => 6,
        };
    let round = _mm256_set1_epi32(1 << (shift - 1));
    let shift = _mm_cvtsi32_si128(shift as i32);
    let rounded = |v| _mm256_sra_epi32(_mm256_add_epi32(v, round), shift);
    for i in 0..h {
        for (k, to) in plane.row_mut(x, y + i, w).chunks_mut(LANES).enumerate() {
            let [a0, a1] = preds[0].load(i, k * LANES, to.len());
            let [b0, b1] = preds[1].load(i, k * LANES, to.len());
            let v = match blend {
                Blend::Average => [_mm256_add_epi32(a0, b0), _mm256_add_epi32(a1, b1)],
                Blend::Distance { fwd, bck } => {
                    let (fwd, bck) = (_mm256_set1_epi32(fwd as i32), _mm256_set1_epi32(bck as i32));
                    let weigh = |a, b| {
                        _mm256_add_epi32(_mm256_mullo_epi32(a, fwd), _mm256_mullo_epi32(b, bck))
                    };
                    [weigh(a0, b0), weigh(a1, b1)]
                }
                Blend::Mask(mask) => {
                    let m = weights(mask, i, k * LANES, to.len());
                    // m * a + (64 - m) * b
                    let weigh = |a, b, m| {
                        let difference = _mm256_mullo_epi32(_mm256_sub_epi32(a, b), m);
                        _mm256_add_epi32(_mm256_slli_epi32::<6>(b), difference)
                    };
                    let low = _mm256_cvtepi16_epi32(_mm256_castsi256_si128(m));
                    let high = _mm256_cvtepi16_epi32(_mm256_extracti128_si256::<1>(m));
                    [weigh(a0, b0, low), weigh(a1, b1, high)]
                }
            };
            store_row(to, clip(narrow(v.map(rounded)), max));
        }
    }
}

#[target_feature(enable = "avx2")]
fn inter_intra<P: Pixel>(
    plane: &mut PlaneMut<'_, P>,
    ((x, y), (w, h)): Region,
    pred: Pred<'_>,
    mask: &Mask<'_>,
    bit_depth: BitDepth,
) {
    let max = largest(bit_depth);
    for i in 0..h {
        for (k, to) in plane.row_mut(x, y + i, w).chunks_mut(LANES).enumerate() {
            let inter = clip(narrow(pred.load(i, k * LANES, to.len())), max);
            let m = weights(mask, i, k * LANES, to.len());
            store_row(to, blend64(load_row(to), inter, m));
        }
    }
}

#[target_feature(enable = "avx2")]
fn overlap<P: Pixel>(
    plane: &mut PlaneMut<'_, P>,
    ((x, y), (w, h)): Region,
    pred: Pred<'_>,
    mask: &[u8],
    from_left: bool,
    bit_depth: BitDepth,
) {
    let max = largest(bit_depth);
    for i in 0..h {
        for (k, to) in plane.row_mut(x, y + i, w).chunks_mut(LANES).enumerate() {
            let other = clip(narrow(pred.load(i, k * LANES, to.len())), max);
            let m = if from_left {
                let at = k * LANES;
                load_row(mask.get(at..at + to.len()).unwrap_or_default())
            } else {
                _mm256_set1_epi16(i16::from(mask.get(i).copied().unwrap_or(0)))
            };
            store_row(to, blend64(load_row(to), other, m));
        }
    }
}

#[target_feature(enable = "avx2")]
fn difference_weights(
    preds: [Pred<'_>; 2],
    (w, h): (usize, usize),
    inverse: bool,
    shift: u32,
    mask: &mut [u8],
) {
    let round = _mm256_set1_epi32(1 << (shift - 1));
    // The rounding shift, then the division by 16.
    let shift = _mm_cvtsi32_si128(shift as i32 + 4);
    let (base, most) = (_mm256_set1_epi16(38), _mm256_set1_epi16(64));
    for (i, row) in mask.chunks_exact_mut(w).take(h).enumerate() {
        for (k, to) in row.chunks_mut(LANES).enumerate() {
            let a = preds[0].load(i, k * LANES, to.len());
            let b = preds[1].load(i, k * LANES, to.len());
            let sixteenths = |a, b| {
                let difference = _mm256_abs_epi32(_mm256_sub_epi32(a, b));
                _mm256_srl_epi32(_mm256_add_epi32(difference, round), shift)
            };
            let v = narrow([sixteenths(a[0], b[0]), sixteenths(a[1], b[1])]);
            let m = _mm256_min_epi16(_mm256_adds_epi16(v, base), most);
            store_row(
                to,
                if inverse {
                    _mm256_sub_epi16(most, m)
                } else {
                    m
                },
            );
        }
    }
}
