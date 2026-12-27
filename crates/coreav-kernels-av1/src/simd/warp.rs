//! The block warp process (section 7.11.3.5), whose filter changes from
//! sample to sample.

use core::arch::x86_64::*;

use super::transform::transpose8_halves;
use super::{Avx2, load_half, load_quarter, load_samples, store, store_half};
use crate::warp::{Position, Warp, filter};
use crate::{Pixel, Plane};

/// The samples of a row that a vector loads: the 15 the 8 filters of a row
/// read, from 7 before the position on, and one more.
const REACH: usize = 16;

impl Avx2 {
    /// The 8 by 8 predictions of [`crate::block_warp`] at `position`, or
    /// `None` when a filter is not one of the table's.
    pub(crate) fn warp<P: Pixel>(
        self,
        reference: &Plane<'_, P>,
        warp: &Warp,
        position: &Position,
    ) -> Option<[[i16; 8]; 8]> {
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe { block(reference, warp, position) }
    }
}

#[target_feature(enable = "avx2")]
fn block<P: Pixel>(
    reference: &Plane<'_, P>,
    warp: &Warp,
    position: &Position,
) -> Option<[[i16; 8]; 8]> {
    let shear = &warp.shear;
    let mut rows = [_mm_setzero_si128(); 16];
    let rounding = Rounding::new(warp.round0, 0);
    for (row, i1) in rows.iter_mut().zip(-7i64..8) {
        let samples = reach(reference, warp, position, i1)?;
        let first = position.sx4 + shear.beta * i1 - 4 * shear.alpha;
        *row = eight(|i| load_half(&samples, i), first, shear.alpha, &rounding)?;
    }
    let mut halves = [_mm256_setzero_si256(); 8];
    let (top, bottom) = rows.split_at(8);
    for (both, (&top, &bottom)) in halves.iter_mut().zip(top.iter().zip(bottom)) {
        *both = _mm256_set_m128i(bottom, top);
    }
    let mut columns = [[0i16; REACH]; 8];
    for (column, v) in columns.iter_mut().zip(transpose8_halves(halves)) {
        store(column, 0, v);
    }
    let rounding = Rounding::new(warp.round1, warp.bias);
    let mut pred = [[0i16; 8]; 8];
    for ((r, to), i1) in pred.iter_mut().enumerate().zip(-4i64..4) {
        let first = position.sy4 + shear.delta * i1 - 4 * shear.gamma;
        let window = |c: usize| match columns.get(c) {
            Some(column) => load_half(column, r),
            None => _mm_setzero_si128(),
        };
        store_half(to, 0, eight(window, first, shear.gamma, &rounding)?);
    }
    Some(pred)
}

/// `Round2( v, shift )` less a bias.
struct Rounding {
    add: __m256i,
    shift: __m128i,
}

impl Rounding {
    #[inline]
    #[target_feature(enable = "avx2")]
    fn new(shift: u32, bias: i64) -> Self {
        Rounding {
            add: _mm256_set1_epi32((1 << (shift - 1)) - ((bias as i32) << shift)),
            shift: _mm_cvtsi32_si128(shift as i32),
        }
    }
}

/// The samples from 7 columns before the position on, in the row `i1` from
/// it, with the picture's edges repeated.
#[inline]
#[target_feature(enable = "avx2")]
fn reach<P: Pixel>(
    reference: &Plane<'_, P>,
    warp: &Warp,
    position: &Position,
    i1: i64,
) -> Option<[i16; REACH]> {
    let y = (position.iy4 + i1).clamp(0, warp.last_y as i64) as usize;
    let row = reference.data.get(y * reference.stride..)?;
    let first = position.ix4 - 7;
    let mut samples = [0; REACH];
    if let Ok(first) = usize::try_from(first)
        && first + REACH - 2 <= warp.last_x
        && let Some(row) = row.get(first..first + REACH)
    {
        store(&mut samples, 0, load_samples(row, 0));
        return Some(samples);
    }
    let row = row.get(..=warp.last_x)?;
    for (to, x) in samples.iter_mut().zip(first..) {
        *to = row.get(x.clamp(0, warp.last_x as i64) as usize)?.get() as i16;
    }
    Some(samples)
}

/// The sums of the 8 samples of each `window( i )`, `i` from 0 to 7, weighed
/// by the filter at `first + i * step`.
#[inline]
#[target_feature(enable = "avx2")]
fn eight(
    window: impl Fn(usize) -> __m128i,
    first: i64,
    step: i64,
    rounding: &Rounding,
) -> Option<__m128i> {
    let mut taps = [_mm_setzero_si128(); 8];
    let mut position = first;
    for taps in &mut taps {
        *taps = load_quarter(&filter(position)?, 0);
        position += step;
    }
    let (low, high) = taps.split_at(4);
    let mut products = [_mm256_setzero_si256(); 4];
    for (i, (products, (&low, &high))) in products.iter_mut().zip(low.iter().zip(high)).enumerate()
    {
        let taps = _mm256_cvtepi8_epi16(_mm_unpacklo_epi64(low, high));
        let samples = _mm256_set_m128i(window(i + 4), window(i));
        *products = _mm256_madd_epi16(samples, taps);
    }
    let [a, b, c, d] = products;
    let sums = _mm256_hadd_epi32(_mm256_hadd_epi32(a, b), _mm256_hadd_epi32(c, d));
    let sums = _mm256_sra_epi32(_mm256_add_epi32(sums, rounding.add), rounding.shift);
    Some(_mm_packs_epi32(
        _mm256_castsi256_si128(sums),
        _mm256_extracti128_si256::<1>(sums),
    ))
}
