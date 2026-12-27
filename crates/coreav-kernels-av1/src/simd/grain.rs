//! The add noise synthesis process of film grain (section 7.18.3.5): the
//! indexes of chroma samples into the scaling table, and adding the scaled
//! noise.

use core::arch::x86_64::*;

use super::{Avx2, clip, copy, load, load_row, store_row};
use crate::grain::{Blend, Merge};
use crate::{BitDepth, Pixel};

/// The samples of a row processed at once.
const LANES: usize = 16;

impl Avx2 {
    /// Turns the luma averages `index` of the samples `row` into indexes
    /// into the scaling table.
    pub(crate) fn merge_grain_index<P: Pixel>(
        self,
        index: &mut [u16],
        row: &[P],
        by: Merge,
        bit_depth: BitDepth,
    ) {
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe { merge(index, row, by, bit_depth) }
    }

    /// Adds `noise`, scaled by the table's entries at `index` and a shift of
    /// 8 to 15, to the samples `row`.
    pub(crate) fn add_noise<P: Pixel>(
        self,
        row: &mut [P],
        index: &[u16],
        noise: &[i16],
        by: Blend<'_>,
    ) {
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe { add_noise(row, index, noise, by) }
    }
}

#[target_feature(enable = "avx2")]
fn merge<P: Pixel>(index: &mut [u16], row: &[P], by: Merge, bit_depth: BitDepth) {
    let mults = _mm256_set1_epi32((i32::from(by.luma_mult) & 0xffff) | (i32::from(by.mult) << 16));
    let offset = _mm256_set1_epi32(by.offset);
    let max = _mm256_set1_epi16(bit_depth.max() as i16);
    for (index, row) in index.chunks_mut(LANES).zip(row.chunks(LANES)) {
        let (average, sample) = (load_row(index), load_row(row));
        let merged = |pairs| {
            let combined = _mm256_srai_epi32::<6>(_mm256_madd_epi16(pairs, mults));
            _mm256_add_epi32(combined, offset)
        };
        let v = _mm256_packs_epi32(
            merged(_mm256_unpacklo_epi16(average, sample)),
            merged(_mm256_unpackhi_epi16(average, sample)),
        );
        store_row(index, clip(v, max));
    }
}

#[target_feature(enable = "avx2")]
fn add_noise<P: Pixel>(row: &mut [P], index: &[u16], noise: &[i16], by: Blend<'_>) {
    let (min, max) = (
        _mm256_set1_epi16(by.min as i16),
        _mm256_set1_epi16(by.max as i16),
    );
    // Round2( scale * noise, shift ), as
    // ( ( scale << ( 15 - shift ) ) * noise + 2^14 ) >> 15: a scale is at
    // most 255, which leaves room for the 7 bits of the smallest shift.
    let up = _mm_cvtsi32_si128(15 - by.shift as i32);
    let rows = row.chunks_mut(LANES).zip(index.chunks(LANES));
    for ((to, index), noise) in rows.zip(noise.chunks(LANES)) {
        let mut scales = [0i16; LANES];
        for (scale, &index) in scales.iter_mut().zip(index) {
            *scale = by.scaling.get(usize::from(index)).copied().unwrap_or(0);
        }
        let mut last = [0i16; LANES];
        let noise = if noise.len() == LANES {
            load(noise, 0)
        } else {
            copy(&mut last, noise);
            load(&last, 0)
        };
        let scale = _mm256_sll_epi16(load(&scales, 0), up);
        let v = _mm256_add_epi16(load_row(to), _mm256_mulhrs_epi16(scale, noise));
        store_row(to, _mm256_min_epi16(_mm256_max_epi16(v, min), max));
    }
}
