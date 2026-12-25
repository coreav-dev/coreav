//! The writes of inter predictions into the frame: single, compound and
//! inter-intra ones (sections 7.11.3.1 and 7.11.3.14), the difference
//! weight mask (section 7.11.3.12) and overlap blending (section
//! 7.11.3.10).

use core::arch::x86_64::*;

use super::{Avx2, Rows, RowsMut, clip, copy, load, load_half, load_quarter, load_row, store_row};
use crate::compound::COMPOUND_BIAS;
use crate::{BitDepth, Blend, Mask, Pixel, PlaneMut};

/// The columns written at once.
const LANES: usize = 16;

/// A block of a plane: its first column and row, then its width and height.
type Region = ((usize, usize), (usize, usize));

/// Predictions held as rows `stride` apart.
#[derive(Clone, Copy)]
struct Pred<'a> {
    data: &'a [i16],
    stride: usize,
}

impl Avx2 {
    /// [`crate::write_prediction`] of a block the caller checked.
    pub(crate) fn write_prediction<P: Pixel>(
        self,
        plane: &mut PlaneMut<'_, P>,
        region: Region,
        data: &[i16],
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
        preds: [&[i16]; 2],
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
        data: &[i16],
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
        data: &[i16],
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
        preds: [&[i16]; 2],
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

/// The up to 16 values of `row`, then zeros.
#[inline]
#[target_feature(enable = "avx2")]
fn load_pred(row: &[i16]) -> __m256i {
    match row.len() {
        LANES.. => load(row, 0),
        8 => _mm256_zextsi128_si256(load_half(row, 0)),
        4 => _mm256_zextsi128_si256(load_quarter(row, 0)),
        _ => {
            let mut all = [0; LANES];
            copy(&mut all, row);
            load(&all, 0)
        }
    }
}

/// Sets each row of `N` samples of `plane` from `(x, y)` to `f` of its
/// number, itself and the rows of `preds`.
#[inline]
#[target_feature(enable = "avx2")]
fn strip<P: Pixel, const N: usize, const K: usize>(
    plane: &mut PlaneMut<'_, P>,
    (x, y, h): (usize, usize, usize),
    preds: [Pred<'_>; K],
    column: usize,
    f: impl Fn(usize, &[P], [__m256i; K]) -> __m256i,
) {
    let stride = plane.stride;
    let to = RowsMut::<P, N>::new(plane.data, y * stride + x + column, stride);
    let mut from = preds.map(|pred| Rows::<i16, N>::new(pred.data, column, pred.stride));
    for (i, to) in to.take(h).enumerate() {
        let mut rows = [_mm256_setzero_si256(); K];
        for (row, from) in rows.iter_mut().zip(&mut from) {
            if let Some(from) = from.next() {
                *row = load_pred(from);
            }
        }
        let v = f(i, to, rows);
        store_row(to, v);
    }
}

/// Sets the samples of `region` to `f` of their row and first column in it,
/// themselves and the values of `preds`, up to 16 at once.
#[inline]
#[target_feature(enable = "avx2")]
fn strips<P: Pixel, const K: usize>(
    plane: &mut PlaneMut<'_, P>,
    ((x, y), (w, h)): Region,
    preds: [Pred<'_>; K],
    f: impl Fn((usize, usize), &[P], [__m256i; K]) -> __m256i,
) {
    for column in (0..w).step_by(LANES) {
        let f = |i: usize, to: &[P], rows| f((i, column), to, rows);
        match w - column {
            LANES.. => strip::<P, 16, K>(plane, (x, y, h), preds, column, f),
            8 => strip::<P, 8, K>(plane, (x, y, h), preds, column, f),
            4 => strip::<P, 4, K>(plane, (x, y, h), preds, column, f),
            n => {
                for i in 0..h {
                    let to = plane.row_mut(x + column, y + i, n);
                    let rows = preds.map(|pred| {
                        let at = i * pred.stride + column;
                        load_pred(pred.data.get(at..at + n).unwrap_or_default())
                    });
                    let v = f(i, to, rows);
                    store_row(to, v);
                }
            }
        }
    }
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
    region: Region,
    pred: Pred<'_>,
    bit_depth: BitDepth,
) {
    let max = largest(bit_depth);
    strips(plane, region, [pred], |_, _, [v]| clip(v, max));
}

#[target_feature(enable = "avx2")]
fn compound<P: Pixel>(
    plane: &mut PlaneMut<'_, P>,
    region: Region,
    preds: [Pred<'_>; 2],
    blend: Blend<'_>,
    post: u32,
    bit_depth: BitDepth,
) {
    let max = largest(bit_depth);
    // The sum of the two weights is 1 shifted by this.
    let weight = match blend {
        Blend::Average => 1,
        Blend::Distance { .. } => 4,
        Blend::Mask(_) => 6,
    };
    let shift = post + weight;
    let round = _mm256_set1_epi32((1 << (shift - 1)) + ((COMPOUND_BIAS as i32) << weight));
    let shift = _mm_cvtsi32_si128(shift as i32);
    let both = match blend {
        Blend::Distance { fwd, bck } => [fwd, bck],
        _ => [1, 1],
    }
    .map(|weight| _mm256_set1_epi16(weight as i16));
    let blended = |a, b, [fwd, bck]: [__m256i; 2]| {
        let half = |samples, weights| {
            let sum = _mm256_madd_epi16(samples, weights);
            _mm256_sra_epi32(_mm256_add_epi32(sum, round), shift)
        };
        let v = _mm256_packs_epi32(
            half(_mm256_unpacklo_epi16(a, b), _mm256_unpacklo_epi16(fwd, bck)),
            half(_mm256_unpackhi_epi16(a, b), _mm256_unpackhi_epi16(fwd, bck)),
        );
        clip(v, max)
    };
    if let Blend::Mask(mask) = blend {
        strips(plane, region, preds, |(i, x), to, [a, b]| {
            let m = weights(mask, i, x, to.len());
            blended(a, b, [m, _mm256_sub_epi16(_mm256_set1_epi16(64), m)])
        });
    } else {
        strips(plane, region, preds, |_, _, [a, b]| blended(a, b, both));
    }
}

#[target_feature(enable = "avx2")]
fn inter_intra<P: Pixel>(
    plane: &mut PlaneMut<'_, P>,
    region: Region,
    pred: Pred<'_>,
    mask: &Mask<'_>,
    bit_depth: BitDepth,
) {
    let max = largest(bit_depth);
    strips(plane, region, [pred], |(i, x), to, [v]| {
        let m = weights(mask, i, x, to.len());
        blend64(load_row(to), clip(v, max), m)
    });
}

#[target_feature(enable = "avx2")]
fn overlap<P: Pixel>(
    plane: &mut PlaneMut<'_, P>,
    region: Region,
    pred: Pred<'_>,
    mask: &[u8],
    from_left: bool,
    bit_depth: BitDepth,
) {
    let max = largest(bit_depth);
    strips(plane, region, [pred], |(i, x), to, [v]| {
        let m = if from_left {
            load_row(mask.get(x..x + to.len()).unwrap_or_default())
        } else {
            _mm256_set1_epi16(i16::from(mask.get(i).copied().unwrap_or(0)))
        };
        blend64(load_row(to), clip(v, max), m)
    });
}

#[target_feature(enable = "avx2")]
fn difference_weights(
    preds: [Pred<'_>; 2],
    (w, h): (usize, usize),
    inverse: bool,
    shift: u32,
    mask: &mut [u8],
) {
    let round = _mm256_set1_epi16(1 << (shift - 1));
    // The rounding shift, then the division by 16.
    let shift = _mm_cvtsi32_si128(shift as i32 + 4);
    let (base, most) = (_mm256_set1_epi16(38), _mm256_set1_epi16(64));
    let Some(mut mask) = PlaneMut::new(mask, w, w, h) else {
        return;
    };
    strips(&mut mask, ((0, 0), (w, h)), preds, |_, _, [a, b]| {
        // Up to 57585, so without a sign.
        let difference = _mm256_sub_epi16(_mm256_max_epi16(a, b), _mm256_min_epi16(a, b));
        let v = _mm256_srl_epi16(_mm256_adds_epu16(difference, round), shift);
        let m = _mm256_min_epi16(_mm256_add_epi16(v, base), most);
        if inverse {
            _mm256_sub_epi16(most, m)
        } else {
            m
        }
    });
}
