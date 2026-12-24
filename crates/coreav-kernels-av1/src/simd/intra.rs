//! The smooth, Paeth and directional intra predictors (sections 7.11.2.2,
//! 7.11.2.4 and 7.11.2.6), from edges that are filtered and upsampled.

use core::arch::x86_64::*;

use super::transform::{transpose8_halves, transpose16};
use super::{Avx2, load, load_row, store, store_row};
use crate::Pixel;
use crate::intra::{EDGE_START, Edge, IntraMode, Target, sm_weights};

/// The samples predicted at once.
const LANES: usize = 16;

/// An edge with the step along it of one row or column, `dx` or `dy`, and
/// 1 when it is upsampled.
type Slope<'a> = (&'a Edge, i64, u32);

impl Avx2 {
    /// The basic intra prediction process.
    pub(crate) fn paeth<P: Pixel>(self, to: &mut Target<'_, '_, P>, above: &Edge, left: &Edge) {
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe { paeth(to, above, left) }
    }

    /// The smooth intra prediction process.
    pub(crate) fn smooth<P: Pixel>(
        self,
        to: &mut Target<'_, '_, P>,
        above: &Edge,
        left: &Edge,
        mode: IntraMode,
    ) {
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe { smooth(to, above, left, mode) }
    }

    /// The directional intra prediction process at an angle other than 90
    /// and 180, from the edges above and to the left. Below 90 degrees the
    /// entries of the edge above from `max_base_x` on are all the same.
    pub(crate) fn directional<P: Pixel>(
        self,
        to: &mut Target<'_, '_, P>,
        [above, left]: [Slope<'_>; 2],
        p_angle: i32,
        max_base_x: i64,
    ) {
        // SAFETY: `self` proves that the CPU has AVX2.
        unsafe {
            if p_angle < 90 {
                from_above(to, above, max_base_x);
            } else {
                let above = (p_angle < 180).then_some(above);
                if to.w.max(to.h) <= 16 {
                    from_left::<P, 16, { 16 * 16 }>(to, above, left);
                } else {
                    from_left::<P, 64, { 64 * 64 }>(to, above, left);
                }
            }
        }
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn all(v: u16) -> __m256i {
    _mm256_set1_epi16(v as i16)
}

/// `edge[ i ]`.
#[inline]
fn at(edge: &Edge, i: usize) -> u16 {
    edge.get(EDGE_START + i).copied().unwrap_or(0)
}

#[target_feature(enable = "avx2")]
fn paeth<P: Pixel>(to: &mut Target<'_, '_, P>, above: &Edge, left: &Edge) {
    let top_left = all(edge_before(above));
    for i in 0..to.h {
        let l = all(at(left, i));
        // base - AboveRow[ j ] is the same for the whole row.
        let p_top = _mm256_abs_epi16(_mm256_sub_epi16(l, top_left));
        for (to, j) in to.row(i).chunks_mut(LANES).zip((0..).step_by(LANES)) {
            let a = load(above, EDGE_START + j);
            let step = _mm256_sub_epi16(a, top_left);
            let p_left = _mm256_abs_epi16(step);
            let p_top_left = _mm256_sub_epi16(_mm256_add_epi16(step, l), top_left);
            let p_top_left = _mm256_abs_epi16(p_top_left);
            let not_top = _mm256_cmpgt_epi16(p_top, p_top_left);
            let not_left = _mm256_or_si256(
                _mm256_cmpgt_epi16(p_left, p_top),
                _mm256_cmpgt_epi16(p_left, p_top_left),
            );
            let other = _mm256_blendv_epi8(a, top_left, not_top);
            store_row(to, _mm256_blendv_epi8(l, other, not_left));
        }
    }
}

/// `edge[ -1 ]`.
fn edge_before(edge: &Edge) -> u16 {
    edge.get(EDGE_START - 1).copied().unwrap_or(0)
}

/// A vector of pairs of `a` and `b`, both below 2^15.
#[inline]
#[target_feature(enable = "avx2")]
fn pair(a: u16, b: u16) -> __m256i {
    _mm256_set1_epi32(i32::from(a) | i32::from(b) << 16)
}

#[target_feature(enable = "avx2")]
fn smooth<P: Pixel>(to: &mut Target<'_, '_, P>, above: &Edge, left: &Edge, mode: IntraMode) {
    let (wx, wy) = (sm_weights(to.log2w), sm_weights(to.log2h));
    let (bottom_left, top_right) = (at(left, to.h - 1), at(above, to.w - 1));
    let (down, across) = (mode != IntraMode::SmoothH, mode != IntraMode::SmoothV);
    let bits = if down && across { 9 } else { 8 };
    let (half, shift) = (_mm256_set1_epi32(1 << (bits - 1)), _mm_cvtsi32_si128(bits));
    let below = all(bottom_left);
    let one = all(256);
    for (i, &wy) in wy.iter().enumerate().take(to.h) {
        let (l, wy) = (pair(at(left, i), top_right), u16::from(wy));
        let wy = pair(wy, 256 - wy);
        for (to, j) in to.row(i).chunks_mut(LANES).zip((0..).step_by(LANES)) {
            let (mut low, mut high) = (half, half);
            if down {
                let a = load(above, EDGE_START + j);
                low = _mm256_add_epi32(low, _mm256_madd_epi16(_mm256_unpacklo_epi16(a, below), wy));
                high =
                    _mm256_add_epi32(high, _mm256_madd_epi16(_mm256_unpackhi_epi16(a, below), wy));
            }
            if across {
                let wx = load_row(wx.get(j..j + to.len()).unwrap_or_default());
                let rest = _mm256_sub_epi16(one, wx);
                low = _mm256_add_epi32(low, _mm256_madd_epi16(_mm256_unpacklo_epi16(wx, rest), l));
                high =
                    _mm256_add_epi32(high, _mm256_madd_epi16(_mm256_unpackhi_epi16(wx, rest), l));
            }
            let (low, high) = (_mm256_srl_epi32(low, shift), _mm256_srl_epi32(high, shift));
            store_row(to, _mm256_packus_epi32(low, high));
        }
    }
}

/// The interpolated samples at 16 positions of `edge`, or 8 when it is
/// `upsampled`, from the one `position` sixty-fourths of a sample from
/// index 0 on, each a sample after the last. A position before index -16
/// gives 0.
#[inline]
#[target_feature(enable = "avx2")]
fn along((edge, _, upsampled): Slope<'_>, position: i64) -> __m256i {
    let base = position >> (6 - upsampled);
    let shift = ((position << upsampled) >> 1) & 0x1f;
    let Ok(start) = usize::try_from(EDGE_START as i64 + base) else {
        return _mm256_setzero_si256();
    };
    let v = load(edge, start);
    let (a, b) = if upsampled == 1 {
        let every_other = |v| {
            let v = _mm256_packus_epi32(v, _mm256_setzero_si256());
            _mm256_permute4x64_epi64::<0b1000>(v)
        };
        let even = _mm256_and_si256(v, _mm256_set1_epi32(0xffff));
        (every_other(even), every_other(_mm256_srli_epi32::<16>(v)))
    } else {
        (v, load(edge, start + 1))
    };
    // Round2( a * ( 32 - shift ) + b * shift, 5 ), as
    // a + ( ( ( b - a ) * ( shift << 10 ) + 2^14 ) >> 15 ).
    let step = _mm256_mulhrs_epi16(_mm256_sub_epi16(b, a), all((shift as u16) << 10));
    _mm256_add_epi16(a, step)
}

/// The prediction at an angle below 90 degrees.
#[target_feature(enable = "avx2")]
fn from_above<P: Pixel>(to: &mut Target<'_, '_, P>, above: Slope<'_>, max_base_x: i64) {
    let (_, dx, upsampled) = above;
    for i in 0..to.h {
        // From maxBaseX on every position gives the same.
        let position = ((i as i64 + 1) * dx).min(max_base_x << (6 - upsampled));
        for (to, j) in to.row(i).chunks_mut(LANES).zip((0..).step_by(LANES)) {
            store_row(to, along(above, position + (j << 6)));
        }
    }
}

/// The prediction at an angle above 90 degrees, where a sample whose
/// position on the edge above, if that is given, is not before the corner
/// comes from there and the others from the left. `AREA` is `SIDE` squared
/// and no side of the block is longer than `SIDE`.
#[target_feature(enable = "avx2")]
fn from_left<P: Pixel, const SIDE: usize, const AREA: usize>(
    to: &mut Target<'_, '_, P>,
    above: Option<Slope<'_>>,
    left: Slope<'_>,
) {
    let (_, dy, _) = left;
    // Below 180 degrees the positions run up the edge, above it down.
    let dy = if above.is_some() { -dy } else { dy };
    // The block with its rows and columns exchanged.
    let mut turned = [0u16; AREA];
    for j in 0..to.w {
        for i in (0..to.h).step_by(LANES) {
            let position = (j as i64 + 1) * dy + ((i as i64) << 6);
            store(&mut turned, j * SIDE + i, along(left, position));
        }
    }
    let small = to.w <= 8 && to.h <= 8;
    let places = _mm256_setr_epi16(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
    for top in (0..to.h).step_by(LANES) {
        for start in (0..to.w).step_by(LANES) {
            let mut lines = [[_mm256_setzero_si256(); 8]; 2];
            for (k, line) in lines.iter_mut().flatten().enumerate() {
                *line = load(&turned, (start + k) * SIDE + top);
            }
            let lines = if small {
                [transpose8_halves(lines[0]), lines[1]]
            } else {
                transpose16(lines)
            };
            for (i, &line) in (top..to.h).zip(lines.iter().flatten()) {
                let mut v = line;
                if let Some(above) = above {
                    let (_, dx, upsampled) = above;
                    let position = ((start as i64) << 6) - (i as i64 + 1) * dx;
                    let base = _mm256_add_epi16(
                        _mm256_set1_epi16((position >> (6 - upsampled)) as i16),
                        _mm256_sll_epi16(places, _mm_cvtsi32_si128(upsampled as i32)),
                    );
                    let before = _mm256_set1_epi16(-(1 << upsampled) - 1);
                    let from_above = _mm256_cmpgt_epi16(base, before);
                    v = _mm256_blendv_epi8(v, along(above, position), from_above);
                }
                let w = to.w;
                if let Some(to) = to.row(i).get_mut(start..w.min(start + LANES)) {
                    store_row(to, v);
                }
            }
        }
    }
}
