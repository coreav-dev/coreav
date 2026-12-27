//! The predict chroma from luma process (section 7.11.5).

use core::arch::x86_64::*;

use super::{Avx2, clip, load, load_row, store, store_half, store_row};
use crate::{BitDepth, Cfl, Pixel, Plane, PlaneMut};

/// The most columns and rows of a block.
const SIDE: usize = 32;
/// The 16-bit elements of a vector.
const LANES: usize = 16;

impl Avx2 {
    /// [`crate::predict_cfl`] of a block the caller checked, or `None`, with
    /// nothing written, when no whole step of luma columns is inside.
    pub(crate) fn predict_cfl<P: Pixel>(
        self,
        chroma: &mut PlaneMut<'_, P>,
        luma: &Plane<'_, P>,
        cfl: &Cfl,
        bit_depth: BitDepth,
    ) -> Option<()> {
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe { predict(chroma, luma, cfl, bit_depth) }
    }
}

#[target_feature(enable = "avx2")]
fn predict<P: Pixel>(
    chroma: &mut PlaneMut<'_, P>,
    luma: &Plane<'_, P>,
    cfl: &Cfl,
    bit_depth: BitDepth,
) -> Option<()> {
    let (sub_x, sub_y) = (usize::from(cfl.sub_x), usize::from(cfl.sub_y));
    let (w, h) = (1usize << cfl.log2w, 1usize << cfl.log2h);
    let inside = (cfl.max_luma_w >> sub_x).checked_sub(cfl.x)?.min(w);
    if inside == 0 || cfl.max_luma_w % (1 << sub_x) != 0 {
        return None;
    }
    let one = _mm256_set1_epi16(1);
    let up = _mm_cvtsi32_si128(3 - sub_x as i32 - sub_y as i32);
    let mut l = [0i16; SIDE * SIDE];
    let mut sums = _mm256_setzero_si256();
    for (i, l) in l.chunks_exact_mut(SIDE).enumerate().take(h) {
        let y = ((cfl.y + i) << sub_y).min(cfl.max_luma_h - (1 << sub_y));
        let first = y * luma.stride + (cfl.x << sub_x);
        let row = luma.data.get(first..first + (inside << sub_x))?;
        let below = first + sub_y * luma.stride;
        let below = luma.data.get(below..below + (inside << sub_x))?;
        let steps = row.chunks(LANES).zip(below.chunks(LANES));
        for (k, (row, below)) in steps.enumerate() {
            let mut v = load_row(row);
            if cfl.sub_y {
                v = _mm256_add_epi16(v, load_row(below));
            }
            if cfl.sub_x {
                let v = _mm256_madd_epi16(v, one);
                let low = _mm256_castsi256_si128(v);
                let v = _mm_packs_epi32(low, _mm256_extracti128_si256::<1>(v));
                store_half(l, k * LANES / 2, _mm_sll_epi16(v, up));
            } else {
                store(l, k * LANES, _mm256_sll_epi16(v, up));
            }
        }
        let last = l.get(inside - 1).copied()?;
        l.get_mut(inside..w)?.fill(last);
        for x in (0..w).step_by(LANES) {
            sums = _mm256_add_epi32(sums, _mm256_madd_epi16(load(l, x), one));
        }
    }
    let mut parts = [0i32; 8];
    store(&mut parts, 0, sums);
    let bits = cfl.log2w + cfl.log2h;
    let average = (parts.iter().sum::<i32>() + (1 << (bits - 1))) >> bits;
    let average = _mm256_set1_epi16(average as i16);
    let max = _mm256_set1_epi16(bit_depth.max() as i16);
    // Round2( alpha * v, 6 ) of magnitudes, as
    // ( ( alpha << 9 ) * v + 2^14 ) >> 15.
    let alpha = _mm256_set1_epi16(cfl.alpha as i16);
    let scale = _mm256_slli_epi16::<9>(_mm256_abs_epi16(alpha));
    for (i, l) in l.chunks_exact(SIDE).enumerate().take(h) {
        let row = chroma.row_mut(cfl.x, cfl.y + i, w);
        for (to, l) in row.chunks_mut(LANES).zip(l.chunks_exact(LANES)) {
            let v = _mm256_sub_epi16(load(l, 0), average);
            let scaled = _mm256_mulhrs_epi16(_mm256_abs_epi16(v), scale);
            let scaled = _mm256_sign_epi16(_mm256_sign_epi16(scaled, v), alpha);
            store_row(to, clip(_mm256_add_epi16(load_row(to), scaled), max));
        }
    }
    Some(())
}
