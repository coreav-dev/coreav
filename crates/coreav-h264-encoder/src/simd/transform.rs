#![allow(unsafe_code)]

use super::Avx2;
use crate::transform::{Forward, Quant, inverse_input_valid};
use std::arch::x86_64::*;

impl Avx2 {
    pub(crate) fn forward(
        self,
        source: &[u8],
        predicted: &[u8],
        at: usize,
        stride: usize,
    ) -> Option<[i32; 16]> {
        let extent = stride.checked_mul(3)?.checked_add(4)?;
        let source = source.get(at..)?.get(..extent)?;
        let predicted = predicted.get(at..)?.get(..extent)?;
        Some(unsafe { forward4(source, predicted, stride) })
    }

    /// The forward core transforms of the 4x4 blocks of a `W` by `W` area
    /// (`W` 8 or 16), in raster order of the blocks.
    #[allow(dead_code)]
    pub(crate) fn forward_blocks<const W: usize, const N: usize>(
        self,
        source: &[u8],
        predicted: &[u8],
        at: usize,
        stride: usize,
    ) -> Option<[[i32; 16]; N]> {
        if !matches!((W, N), (8, 4) | (16, 16)) || stride < W {
            return None;
        }
        let extent = stride.checked_mul(W - 1)?.checked_add(W)?;
        let source = source.get(at..)?.get(..extent)?;
        let predicted = predicted.get(at..)?.get(..extent)?;
        let mut out = [[0; 16]; N];
        if W == 16 {
            for band in 0..4 {
                let start = band * 4 * stride;
                let rows = unsafe {
                    forward_band16(
                        source.as_ptr().add(start),
                        predicted.as_ptr().add(start),
                        stride,
                    )
                };
                let [a, b, c, d] = out.get_mut(band * 4..band * 4 + 4)? else {
                    return None;
                };
                unsafe { store_blocks(rows, [a, b, c, d]) };
            }
        } else {
            let rows = unsafe { forward_band8x2(source.as_ptr(), predicted.as_ptr(), stride) };
            let [a, b, c, d] = &mut out[..] else {
                return None;
            };
            unsafe { store_blocks(rows, [a, b, c, d]) };
        }
        Some(out)
    }

    /// The transforms of four 4x4 blocks into `out`: a band of a 16 samples
    /// wide area (`W` 16) or an 8 by 8 area in raster order (`W` 8).
    #[inline]
    pub(crate) fn forward_four<const W: usize>(
        self,
        source: &[u8],
        predicted: &[u8],
        at: usize,
        stride: usize,
        out: &mut [Forward; 4],
    ) -> Option<()> {
        let rows = match W {
            8 => 8,
            16 => 4,
            _ => return None,
        };
        if stride < W {
            return None;
        }
        let extent = stride.checked_mul(rows - 1)?.checked_add(W)?;
        let source = source.get(at..)?.get(..extent)?;
        let predicted = predicted.get(at..)?.get(..extent)?;
        let rows = unsafe {
            if W == 16 {
                forward_band16(source.as_ptr(), predicted.as_ptr(), stride)
            } else {
                forward_band8x2(source.as_ptr(), predicted.as_ptr(), stride)
            }
        };
        unsafe { store_blocks(rows, Forward::rows(out)) };
        Some(())
    }

    pub(crate) fn zero(self, coefficients: &Forward, quant: &Quant, separate_dc: bool) -> bool {
        let (zero, _, _, _) = quant.parameters();
        unsafe { zero4(coefficients.coefficients(), zero, separate_dc) }
    }

    pub(crate) fn levels(
        self,
        coefficients: &Forward,
        quant: &Quant,
        separate_dc: bool,
    ) -> [i32; 16] {
        if self.zero(coefficients, quant, separate_dc) {
            return [0; 16];
        }
        let (_, bias, reciprocal, _) = quant.parameters();
        let mut out = unsafe { levels4(coefficients.coefficients(), bias, reciprocal) };
        if separate_dc && let Some(dc) = out.first_mut() {
            *dc = 0;
        }
        out
    }

    pub(crate) fn scaled(self, levels: &[i32; 16], scale: &[i32; 16]) -> [i32; 16] {
        unsafe { scaled4(levels, scale) }
    }

    pub(crate) fn inverse(self, coefficients: &[i32; 16]) -> Option<[i32; 16]> {
        if !inverse_input_valid(coefficients) {
            return None;
        }
        let [dc, rest @ ..] = coefficients;
        if rest.iter().all(|&c| c == 0) {
            return (*dc <= 32735).then_some([*dc; 16]);
        }
        unsafe { inverse4(coefficients) }
    }

    #[cfg(test)]
    pub(crate) fn inverse_add(self, coefficients: &[i32; 16], rows: [u32; 4]) -> Option<[u32; 4]> {
        self.reconstruct(coefficients, &[1; 16], None, rows)
    }

    /// The sample rows `rows` with the residual of `levels` added, or `None`
    /// where a scaled coefficient, `dc` in the first one's place or a value
    /// of the inverse transform is out of range.
    pub(crate) fn reconstruct(
        self,
        levels: &[i32; 16],
        scale: &[i32; 16],
        dc: Option<i32>,
        rows: [u32; 4],
    ) -> Option<[u32; 4]> {
        unsafe { reconstruct4(levels, scale, dc, rows) }
    }
}

#[target_feature(enable = "avx2")]
fn combine(a: __m256i, b: __m256i, c: __m256i, d: __m256i) -> __m256i {
    _mm256_blend_epi32::<0xcc>(
        _mm256_blend_epi32::<0xaa>(a, b),
        _mm256_blend_epi32::<0xaa>(c, d),
    )
}

#[target_feature(enable = "avx2")]
fn transpose(a: __m256i, b: __m256i) -> (__m256i, __m256i) {
    let even = _mm256_permute2x128_si256::<0x20>(a, b);
    let odd = _mm256_permute2x128_si256::<0x31>(a, b);
    let low = _mm256_unpacklo_epi32(even, odd);
    let high = _mm256_unpackhi_epi32(even, odd);
    let upper = _mm256_permute2x128_si256::<0x20>(low, high);
    let lower = _mm256_permute2x128_si256::<0x31>(low, high);
    let even = _mm256_unpacklo_epi64(upper, lower);
    let odd = _mm256_unpackhi_epi64(upper, lower);
    (
        _mm256_permute2x128_si256::<0x20>(even, odd),
        _mm256_permute2x128_si256::<0x31>(even, odd),
    )
}

#[target_feature(enable = "avx2")]
fn forward_line(input: __m256i) -> __m256i {
    let a = _mm256_shuffle_epi32::<0x00>(input);
    let b = _mm256_shuffle_epi32::<0x55>(input);
    let c = _mm256_shuffle_epi32::<0xaa>(input);
    let d = _mm256_shuffle_epi32::<0xff>(input);
    let p = _mm256_add_epi32(a, d);
    let q = _mm256_add_epi32(b, c);
    let r = _mm256_sub_epi32(a, d);
    let s = _mm256_sub_epi32(b, c);
    combine(
        _mm256_add_epi32(p, q),
        _mm256_add_epi32(_mm256_add_epi32(r, r), s),
        _mm256_sub_epi32(p, q),
        _mm256_sub_epi32(r, _mm256_add_epi32(s, s)),
    )
}

/// The forward core transform of every four consecutive 16-bit lanes of
/// `x` as one row of a block.
#[target_feature(enable = "avx2")]
fn forward_rows16(x: __m256i) -> __m256i {
    let a = _mm256_shufflehi_epi16::<0x00>(_mm256_shufflelo_epi16::<0x00>(x));
    let b = _mm256_shufflehi_epi16::<0x55>(_mm256_shufflelo_epi16::<0x55>(x));
    let c = _mm256_shufflehi_epi16::<0xaa>(_mm256_shufflelo_epi16::<0xaa>(x));
    let d = _mm256_shufflehi_epi16::<0xff>(_mm256_shufflelo_epi16::<0xff>(x));
    let p = _mm256_add_epi16(a, d);
    let q = _mm256_add_epi16(b, c);
    let r = _mm256_sub_epi16(a, d);
    let s = _mm256_sub_epi16(b, c);
    let first = _mm256_add_epi16(p, q);
    let second = _mm256_add_epi16(_mm256_add_epi16(r, r), s);
    let third = _mm256_sub_epi16(p, q);
    let fourth = _mm256_sub_epi16(r, _mm256_add_epi16(s, s));
    _mm256_blend_epi16::<0xcc>(
        _mm256_blend_epi16::<0x22>(first, second),
        _mm256_blend_epi16::<0x88>(third, fourth),
    )
}

/// The forward core transform down the four rows `[a, b, c, d]`, lane by
/// lane.
#[target_feature(enable = "avx2")]
fn forward_columns16([a, b, c, d]: [__m256i; 4]) -> [__m256i; 4] {
    let p = _mm256_add_epi16(a, d);
    let q = _mm256_add_epi16(b, c);
    let r = _mm256_sub_epi16(a, d);
    let s = _mm256_sub_epi16(b, c);
    [
        _mm256_add_epi16(p, q),
        _mm256_add_epi16(_mm256_add_epi16(r, r), s),
        _mm256_sub_epi16(p, q),
        _mm256_sub_epi16(r, _mm256_add_epi16(s, s)),
    ]
}

/// The transforms of the four 4x4 blocks of a 16 by 4 band whose first
/// rows start at `source` and `predicted`: lane `4 * b + j` of row `i` is
/// coefficient `(i, j)` of block `b`. Residuals of 8-bit samples keep every
/// value within 36 * 255 in magnitude.
#[target_feature(enable = "avx2")]
unsafe fn forward_band16(source: *const u8, predicted: *const u8, stride: usize) -> [__m256i; 4] {
    let row = |j: usize| {
        let (a, b) = unsafe {
            (
                _mm_loadu_si128(source.add(j * stride).cast()),
                _mm_loadu_si128(predicted.add(j * stride).cast()),
            )
        };
        forward_rows16(_mm256_sub_epi16(
            _mm256_cvtepu8_epi16(a),
            _mm256_cvtepu8_epi16(b),
        ))
    };
    forward_columns16([row(0), row(1), row(2), row(3)])
}

/// The transforms of the four 4x4 blocks of an 8 by 8 area, the upper band
/// in the low 128 bits of each row and the lower band in the high.
#[target_feature(enable = "avx2")]
unsafe fn forward_band8x2(source: *const u8, predicted: *const u8, stride: usize) -> [__m256i; 4] {
    let half = |j: usize| {
        let (a, b) = unsafe {
            (
                _mm_loadl_epi64(source.add(j * stride).cast()),
                _mm_loadl_epi64(predicted.add(j * stride).cast()),
            )
        };
        _mm_sub_epi16(_mm_cvtepu8_epi16(a), _mm_cvtepu8_epi16(b))
    };
    let row = |j: usize| forward_rows16(_mm256_set_m128i(half(j + 4), half(j)));
    forward_columns16([row(0), row(1), row(2), row(3)])
}

/// Writes the coefficients of the blocks of `rows`, laid out as
/// [`forward_band16`] gives them, as 32-bit raster rows of `blocks`.
#[target_feature(enable = "avx2")]
unsafe fn store_blocks(rows: [__m256i; 4], mut blocks: [&mut [i32; 16]; 4]) {
    for (i, row) in rows.into_iter().enumerate() {
        let low = _mm256_cvtepi16_epi32(_mm256_castsi256_si128(row));
        let high = _mm256_cvtepi16_epi32(_mm256_extracti128_si256::<1>(row));
        let halves = [
            _mm256_castsi256_si128(low),
            _mm256_extracti128_si256::<1>(low),
            _mm256_castsi256_si128(high),
            _mm256_extracti128_si256::<1>(high),
        ];
        for (block, half) in blocks.iter_mut().zip(halves) {
            unsafe { _mm_storeu_si128(block.as_mut_ptr().add(i * 4).cast(), half) };
        }
    }
}

#[target_feature(enable = "avx2")]
unsafe fn forward4(source: &[u8], predicted: &[u8], stride: usize) -> [i32; 16] {
    let mut rows = [_mm_setzero_si128(); 4];
    for (j, row) in rows.iter_mut().enumerate() {
        let a = unsafe {
            source
                .as_ptr()
                .add(j * stride)
                .cast::<i32>()
                .read_unaligned()
        };
        let b = unsafe {
            predicted
                .as_ptr()
                .add(j * stride)
                .cast::<i32>()
                .read_unaligned()
        };
        *row = _mm_sub_epi32(
            _mm_cvtepu8_epi32(_mm_cvtsi32_si128(a)),
            _mm_cvtepu8_epi32(_mm_cvtsi32_si128(b)),
        );
    }
    let [a, b, c, d] = rows;
    let a = forward_line(_mm256_set_m128i(b, a));
    let b = forward_line(_mm256_set_m128i(d, c));
    let (a, b) = transpose(a, b);
    let (a, b) = transpose(forward_line(a), forward_line(b));
    let mut out = [0; 16];
    unsafe {
        _mm256_storeu_si256(out.as_mut_ptr().cast(), a);
        _mm256_storeu_si256(out.as_mut_ptr().add(8).cast(), b);
    }
    out
}

#[target_feature(enable = "avx2")]
unsafe fn zero4(coefficients: &[i32; 16], zero: &[u32; 16], separate_dc: bool) -> bool {
    for i in 0..2 {
        let values = unsafe { _mm256_loadu_si256(coefficients.as_ptr().add(i * 8).cast()) };
        let bounds = unsafe { _mm256_loadu_si256(zero.as_ptr().add(i * 8).cast()) };
        let exceeded = _mm256_cmpgt_epi32(_mm256_abs_epi32(values), bounds);
        let mut mask = _mm256_movemask_epi8(exceeded);
        if separate_dc && i == 0 {
            mask &= !15;
        }
        if mask != 0 {
            return false;
        }
    }
    true
}

#[target_feature(enable = "avx2")]
unsafe fn levels4(coefficients: &[i32; 16], bias: &[u64; 16], reciprocal: &[u64; 16]) -> [i32; 16] {
    let mut out = [0; 16];
    for i in 0..4 {
        let c = unsafe { _mm_loadu_si128(coefficients.as_ptr().add(i * 4).cast()) };
        let bias = unsafe { _mm256_loadu_si256(bias.as_ptr().add(i * 4).cast()) };
        let reciprocal = unsafe { _mm256_loadu_si256(reciprocal.as_ptr().add(i * 4).cast()) };
        let magnitude = _mm256_cvtepu32_epi64(_mm_abs_epi32(c));
        let numerator = _mm256_add_epi64(_mm256_slli_epi64::<7>(magnitude), bias);
        let magnitude = _mm256_srli_epi64::<40>(_mm256_mul_epu32(numerator, reciprocal));
        let magnitude = _mm256_castsi256_si128(_mm256_permutevar8x32_epi32(
            magnitude,
            _mm256_setr_epi32(0, 2, 4, 6, 0, 0, 0, 0),
        ));
        let sign = _mm_srai_epi32::<31>(c);
        let levels = _mm_sub_epi32(_mm_xor_si128(magnitude, sign), sign);
        unsafe { _mm_storeu_si128(out.as_mut_ptr().add(i * 4).cast(), levels) };
    }
    out
}

#[target_feature(enable = "avx2")]
unsafe fn scaled4(levels: &[i32; 16], scale: &[i32; 16]) -> [i32; 16] {
    let mut out = [0; 16];
    for i in 0..2 {
        let levels = unsafe { _mm256_loadu_si256(levels.as_ptr().add(i * 8).cast()) };
        let scale = unsafe { _mm256_loadu_si256(scale.as_ptr().add(i * 8).cast()) };
        unsafe {
            _mm256_storeu_si256(
                out.as_mut_ptr().add(i * 8).cast(),
                _mm256_mullo_epi32(levels, scale),
            );
        }
    }
    out
}

#[target_feature(enable = "avx2")]
fn inverse_line(input: __m256i) -> (__m256i, __m256i) {
    let a = _mm256_shuffle_epi32::<0x00>(input);
    let b = _mm256_shuffle_epi32::<0x55>(input);
    let c = _mm256_shuffle_epi32::<0xaa>(input);
    let d = _mm256_shuffle_epi32::<0xff>(input);
    let p = _mm256_add_epi32(a, c);
    let q = _mm256_sub_epi32(a, c);
    let r = _mm256_sub_epi32(_mm256_srai_epi32::<1>(b), d);
    let s = _mm256_add_epi32(b, _mm256_srai_epi32::<1>(d));
    let out = combine(
        _mm256_add_epi32(p, s),
        _mm256_add_epi32(q, r),
        _mm256_sub_epi32(q, r),
        _mm256_sub_epi32(p, s),
    );
    let low = _mm256_min_epi32(_mm256_min_epi32(p, q), _mm256_min_epi32(r, s));
    let high = _mm256_max_epi32(_mm256_max_epi32(p, q), _mm256_max_epi32(r, s));
    let invalid = _mm256_or_si256(
        _mm256_cmpgt_epi32(_mm256_set1_epi32(-32768), _mm256_min_epi32(low, out)),
        _mm256_cmpgt_epi32(_mm256_max_epi32(high, out), _mm256_set1_epi32(32767)),
    );
    (out, invalid)
}

#[target_feature(enable = "avx2")]
fn inverse_lanes(a: __m256i, b: __m256i) -> Option<(__m256i, __m256i)> {
    let (a, invalid_a) = inverse_line(a);
    let (b, invalid_b) = inverse_line(b);
    let (a, b) = transpose(a, b);
    let (a, invalid_c) = inverse_line(a);
    let (b, invalid_d) = inverse_line(b);
    let invalid = _mm256_or_si256(
        _mm256_or_si256(invalid_a, invalid_b),
        _mm256_or_si256(invalid_c, invalid_d),
    );
    let round_limit = _mm256_or_si256(
        _mm256_cmpgt_epi32(a, _mm256_set1_epi32(32735)),
        _mm256_cmpgt_epi32(b, _mm256_set1_epi32(32735)),
    );
    if _mm256_movemask_epi8(_mm256_or_si256(invalid, round_limit)) != 0 {
        return None;
    }
    Some(transpose(a, b))
}

#[target_feature(enable = "avx2")]
unsafe fn inverse4(coefficients: &[i32; 16]) -> Option<[i32; 16]> {
    let a = unsafe { _mm256_loadu_si256(coefficients.as_ptr().cast()) };
    let b = unsafe { _mm256_loadu_si256(coefficients.as_ptr().add(8).cast()) };
    let (a, b) = inverse_lanes(a, b)?;
    let mut out = [0; 16];
    unsafe {
        _mm256_storeu_si256(out.as_mut_ptr().cast(), a);
        _mm256_storeu_si256(out.as_mut_ptr().add(8).cast(), b);
    }
    Some(out)
}

#[target_feature(enable = "avx2")]
unsafe fn reconstruct4(
    levels: &[i32; 16],
    scale: &[i32; 16],
    dc: Option<i32>,
    rows: [u32; 4],
) -> Option<[u32; 4]> {
    let scaled = |at: usize| {
        let (levels, scale) = unsafe {
            (
                _mm256_loadu_si256(levels.as_ptr().add(at).cast()),
                _mm256_loadu_si256(scale.as_ptr().add(at).cast()),
            )
        };
        _mm256_mullo_epi32(levels, scale)
    };
    let (mut a, b) = (scaled(0), scaled(8));
    let bias = _mm256_set1_epi32(32768);
    let wide = _mm256_or_si256(_mm256_add_epi32(a, bias), _mm256_add_epi32(b, bias));
    if _mm256_testz_si256(wide, _mm256_set1_epi32(-65536)) == 0 {
        return None;
    }
    if let Some(dc) = dc {
        if i16::try_from(dc).is_err() {
            return None;
        }
        a = _mm256_blend_epi32::<1>(a, _mm256_castsi128_si256(_mm_cvtsi32_si128(dc)));
    }
    let any = _mm256_or_si256(a, b);
    if _mm256_testz_si256(any, any) != 0 {
        return Some(rows);
    }
    let (a, b) = inverse_lanes(a, b)?;
    let round = _mm256_set1_epi32(32);
    let residual = _mm256_packs_epi32(
        _mm256_srai_epi32::<6>(_mm256_add_epi32(a, round)),
        _mm256_srai_epi32::<6>(_mm256_add_epi32(b, round)),
    );
    let [r0, r1, r2, r3] = rows.map(|row| row as i32);
    let samples = _mm256_cvtepu8_epi16(_mm_set_epi32(r3, r1, r2, r0));
    let sum = _mm256_packus_epi16(_mm256_adds_epi16(residual, samples), _mm256_setzero_si256());
    let low = _mm256_castsi256_si128(sum);
    let high = _mm256_extracti128_si256::<1>(sum);
    Some(
        [
            _mm_cvtsi128_si32(low),
            _mm_cvtsi128_si32(high),
            _mm_extract_epi32::<1>(low),
            _mm_extract_epi32::<1>(high),
        ]
        .map(|row| row as u32),
    )
}
