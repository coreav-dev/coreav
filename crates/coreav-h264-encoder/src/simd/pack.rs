use super::*;
use crate::packed::Packed;

/// The place in the packed bytes of each level in scanning order: the packs
/// leave the raster positions 0 to 3, 8 to 11, 4 to 7 and 12 to 15.
const PLACES: [i8; 16] = {
    let mut places = [0; 16];
    let mut i = 0;
    while i < 16 {
        let p = crate::transform::SCAN[i];
        places[i] = (if p / 4 == 1 { p + 4 } else if p / 4 == 2 { p - 4 } else { p }) as i8;
        i += 1;
    }
    places
};

impl Avx2 {
    #[inline]
    pub(crate) fn pack(self, levels: &[i32; 16]) -> ([u8; 16], u16) {
        unsafe { pack(levels) }
    }

    pub(crate) fn pack_macroblock(
        self,
        luma: &[[i32; 16]; 16],
        chroma: &[[[i32; 16]; 4]; 2],
        separate_dc: bool,
        out: &mut Packed,
    ) {
        unsafe { pack_macroblock(luma, chroma, separate_dc, out) }
    }
}

#[target_feature(enable = "avx2")]
#[inline]
fn packed(levels: &[i32; 16], places: __m128i) -> __m128i {
    let (a, b) = levels.split_at(8);
    let load = |half: &[i32]| unsafe { _mm256_loadu_si256(half.as_ptr().cast()) };
    let words = _mm256_packus_epi32(_mm256_abs_epi32(load(a)), _mm256_abs_epi32(load(b)));
    let words = _mm256_min_epu16(words, _mm256_set1_epi16(255));
    let bytes = _mm_packus_epi16(
        _mm256_castsi256_si128(words),
        _mm256_extracti128_si256::<1>(words),
    );
    _mm_shuffle_epi8(bytes, places)
}

#[target_feature(enable = "avx2")]
fn pack(levels: &[i32; 16]) -> ([u8; 16], u16) {
    let places = unsafe { _mm_loadu_si128(PLACES.as_ptr().cast()) };
    let bytes = packed(levels, places);
    let mut out = [0; 16];
    unsafe { _mm_storeu_si128(out.as_mut_ptr().cast(), bytes) };
    let zero = _mm_movemask_epi8(_mm_cmpeq_epi8(bytes, _mm_setzero_si128()));
    (out, !zero as u16)
}

#[target_feature(enable = "avx2")]
fn pack_macroblock(
    luma: &[[i32; 16]; 16],
    chroma: &[[[i32; 16]; 4]; 2],
    separate_dc: bool,
    out: &mut Packed,
) {
    let places = unsafe { _mm_loadu_si128(PLACES.as_ptr().cast()) };
    let ac = _mm_srli_si128::<15>(_mm_set1_epi8(-1));
    let kept = if separate_dc { ac } else { _mm_setzero_si128() };
    let groups = luma.as_chunks::<4>().0.iter().map(|group| (group, kept));
    let groups = groups.chain(chroma.iter().map(|group| (group, ac)));
    let slots = out.levels.as_chunks_mut::<4>().0.iter_mut();
    let slots = slots.zip(out.masks.as_chunks_mut::<4>().0).zip(&mut out.wide);
    for ((group, drop), ((levels, masks), wide)) in groups.zip(slots) {
        let mut all = _mm_setzero_si128();
        for ((block, levels), mask) in group.iter().zip(levels).zip(masks) {
            let bytes = _mm_andnot_si128(drop, packed(block, places));
            all = _mm_or_si128(all, bytes);
            unsafe { _mm_storeu_si128(levels.as_mut_ptr().cast(), bytes) };
            *mask = !_mm_movemask_epi8(_mm_cmpeq_epi8(bytes, _mm_setzero_si128())) as u16;
        }
        let half = _mm_cvtsi128_si64(_mm_or_si128(all, _mm_unpackhi_epi64(all, all)));
        let half = half | half >> 32;
        let half = half | half >> 16;
        *wide = (half | half >> 8) as u8;
    }
}
