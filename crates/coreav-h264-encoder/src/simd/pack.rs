#![allow(unsafe_code)]

use super::Avx2;
use crate::kernels::Packed;
use crate::transform::SCAN;
use std::arch::x86_64::*;

/// The byte of [`narrow`] that holds each level in scanning order: its packs
/// swap the raster positions 4 to 7 with 8 to 11.
#[allow(clippy::indexing_slicing)] // Constant evaluation: out of range fails the build.
const PLACES: [i8; 16] = {
    let mut places = [0; 16];
    let mut i = 0;
    while i < 16 {
        places[i] = match SCAN[i] {
            p @ 4..8 => p + 4,
            p @ 8..12 => p - 4,
            p => p,
        } as i8;
        i += 1;
    }
    places
};

impl Avx2 {
    #[inline]
    pub(crate) fn pack(self, levels: &[i32; 16]) -> ([u8; 16], u16) {
        unsafe { pack(levels) }
    }

    #[inline]
    pub(crate) fn pack_macroblock(
        self,
        luma: &[[i32; 16]; 16],
        chroma: &[[[i32; 16]; 4]; 2],
        separate_dc: bool,
    ) -> Packed {
        unsafe { pack_macroblock(luma, chroma, separate_dc) }
    }
}

/// The magnitudes of `levels` in scanning order, 255 for any larger.
#[inline]
#[target_feature(enable = "avx2")]
fn narrow(levels: &[i32; 16]) -> __m128i {
    let halves = levels.as_ptr().cast::<__m256i>();
    let [a, b] = unsafe {
        [
            _mm256_loadu_si256(halves),
            _mm256_loadu_si256(halves.add(1)),
        ]
    }
    .map(|half| _mm256_min_epu32(_mm256_abs_epi32(half), _mm256_set1_epi32(255)));
    let words = _mm256_packus_epi32(a, b);
    let bytes = _mm_packus_epi16(
        _mm256_castsi256_si128(words),
        _mm256_extracti128_si256::<1>(words),
    );
    _mm_shuffle_epi8(bytes, places())
}

#[inline]
#[target_feature(enable = "avx2")]
fn places() -> __m128i {
    unsafe { _mm_loadu_si128(PLACES.as_ptr().cast()) }
}

/// A bit for each byte that is not 0.
#[inline]
#[target_feature(enable = "avx2")]
fn coded(bytes: __m128i) -> u16 {
    !_mm_movemask_epi8(_mm_cmpeq_epi8(bytes, _mm_setzero_si128())) as u16
}

#[inline]
#[target_feature(enable = "avx2")]
fn store(out: &mut [u8; 16], bytes: __m128i) {
    unsafe { _mm_storeu_si128(out.as_mut_ptr().cast(), bytes) }
}

#[target_feature(enable = "avx2")]
fn pack(levels: &[i32; 16]) -> ([u8; 16], u16) {
    let bytes = narrow(levels);
    let mut magnitudes = [0; 16];
    store(&mut magnitudes, bytes);
    (magnitudes, coded(bytes))
}

#[target_feature(enable = "avx2")]
fn pack_macroblock(
    luma: &[[i32; 16]; 16],
    chroma: &[[[i32; 16]; 4]; 2],
    separate_dc: bool,
) -> Packed {
    let mut packed = Packed::EMPTY;
    let ac = _mm_slli_si128::<1>(_mm_set1_epi8(-1));
    let kept = if separate_dc { ac } else { _mm_set1_epi8(-1) };
    let groups = luma.chunks_exact(4).map(|group| (group, kept));
    let groups = groups.chain(chroma.iter().map(|group| (group.as_slice(), ac)));
    let slots = packed.magnitudes.chunks_exact_mut(4);
    let slots = slots.zip(packed.coded.chunks_exact_mut(4));
    for ((group, kept), ((magnitudes, bits), wide)) in groups.zip(slots.zip(&mut packed.wide)) {
        let mut all = _mm_setzero_si128();
        for ((levels, magnitudes), bits) in group.iter().zip(magnitudes).zip(bits) {
            let bytes = _mm_and_si128(narrow(levels), kept);
            all = _mm_or_si128(all, bytes);
            store(magnitudes, bytes);
            *bits = coded(bytes);
        }
        let all = _mm_or_si128(all, _mm_unpackhi_epi64(all, all));
        let all = _mm_or_si128(all, _mm_srli_epi64::<32>(all));
        let all = _mm_or_si128(all, _mm_srli_epi64::<16>(all));
        *wide = _mm_extract_epi8::<0>(_mm_or_si128(all, _mm_srli_epi64::<8>(all))) as u8;
    }
    packed
}
