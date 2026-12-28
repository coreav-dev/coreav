//! Warped motion (sections 7.11.3.5 to 7.11.3.8) and the blending of
//! overlapped motion compensation (sections 7.11.3.9 and 7.11.3.10).

use crate::compound::{COMPOUND_BIAS, inter_rounds};
#[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
use crate::simd::Avx2;
use crate::tables::{
    DIV_LUT, DIV_LUT_BITS, DIV_LUT_PREC_BITS, LS_MV_MAX, OBMC_MASK_2, OBMC_MASK_4, OBMC_MASK_8,
    OBMC_MASK_16, OBMC_MASK_32, WARP_PARAM_REDUCE_BITS, WARPED_FILTERS, WARPEDDIFF_PREC_BITS,
    WARPEDMODEL_NONDIAGAFFINE_CLAMP, WARPEDMODEL_PREC_BITS, WARPEDMODEL_TRANS_CLAMP,
    WARPEDPIXEL_PREC_SHIFTS,
};
use crate::{BitDepth, Pixel, Plane, PlaneMut, clip1, holds_rows, round2, round2_signed};

const PREC: u32 = WARPEDMODEL_PREC_BITS as u32;

/// `alpha`, `beta`, `gamma` and `delta` of the setup shear process
/// (section 7.11.3.6): the two shears that make an affine transformation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shear {
    /// `alpha`.
    pub alpha: i64,
    /// `beta`.
    pub beta: i64,
    /// `gamma`.
    pub gamma: i64,
    /// `delta`.
    pub delta: i64,
}

/// `Round2Signed( x, n )` (section 4.7) of a product that may need more
/// than 64 bits.
fn round2_signed_wide(x: i128, n: u32) -> i128 {
    let round2 = |x: i128| if n == 0 { x } else { (x + (1 << (n - 1))) >> n };
    if x >= 0 { round2(x) } else { -round2(-x) }
}

/// `divShift` and `divFactor` of the resolve divisor process (section
/// 7.11.3.7), or `None` when `d` is 0.
fn resolve_divisor(d: i128) -> Option<(u32, i128)> {
    let a = d.unsigned_abs();
    if a == 0 {
        return None;
    }
    let n = a.ilog2();
    let e = a - (1 << n);
    let bits = DIV_LUT_BITS as u32;
    let f = if n > bits {
        (e + (1 << (n - bits - 1))) >> (n - bits)
    } else {
        e << (bits - n)
    };
    let factor = i128::from(*DIV_LUT.get(usize::try_from(f).ok()?)?);
    Some((
        n + DIV_LUT_PREC_BITS as u32,
        if d < 0 { -factor } else { factor },
    ))
}

/// The setup shear process (section 7.11.3.6) of `warpParams`: its shears
/// when `warpValid` is 1, or `None` when it is 0 or `warpParams[ 2 ]` is 0.
pub fn setup_shear(params: &[i64; 6]) -> Option<Shear> {
    let clip = |v: i128| v.clamp(-32768, 32767);
    let alpha0 = clip(i128::from(params[2]) - (1 << PREC));
    let beta0 = clip(i128::from(params[3]));
    let (shift, factor) = resolve_divisor(i128::from(params[2]))?;
    let v = i128::from(params[4]) << PREC;
    let gamma0 = clip(round2_signed_wide(v * factor, shift));
    let w = i128::from(params[3]) * i128::from(params[4]);
    let delta0 = clip(i128::from(params[5]) - round2_signed_wide(w * factor, shift) - (1 << PREC));
    let reduce = WARP_PARAM_REDUCE_BITS as u32;
    let reduced = |v: i128| (round2_signed(v as i64, reduce)) << reduce;
    let shear = Shear {
        alpha: reduced(alpha0),
        beta: reduced(beta0),
        gamma: reduced(gamma0),
        delta: reduced(delta0),
    };
    let valid = 4 * shear.alpha.abs() + 7 * shear.beta.abs() < 1 << PREC
        && 4 * shear.gamma.abs() + 4 * shear.delta.abs() < 1 << PREC;
    valid.then_some(shear)
}

/// The warp estimation process (section 7.11.3.8): `LocalWarpParams` from
/// the `CandList` entries `candidates` of a block of `w4` by `h4` 4x4
/// units at `(MiRow, MiCol)` whose `Mv[ 0 ]` is `mv` (row, then column),
/// or `None` when `LocalValid` is 0.
pub fn warp_estimation(
    candidates: &[[i32; 4]],
    (mi_row, mi_col): (usize, usize),
    (w4, h4): (usize, usize),
    mv: [i32; 2],
) -> Option<[i64; 6]> {
    let mid_y = (mi_row * 4 + h4 * 2) as i128 - 1;
    let mid_x = (mi_col * 4 + w4 * 2) as i128 - 1;
    let (suy, sux) = (mid_y * 8, mid_x * 8);
    let (duy, dux) = (suy + i128::from(mv[0]), sux + i128::from(mv[1]));
    let ls_product = |a: i128, b: i128| ((a * b) >> 2) + (a + b);
    let (mut a, mut bx, mut by) = ([[0i128; 2]; 2], [0i128; 2], [0i128; 2]);
    let max = LS_MV_MAX as i128;
    for c in candidates {
        let sy = i128::from(c[0]) - suy;
        let sx = i128::from(c[1]) - sux;
        let dy = i128::from(c[2]) - duy;
        let dx = i128::from(c[3]) - dux;
        if (sx - dx).abs() < max && (sy - dy).abs() < max {
            a[0][0] += ls_product(sx, sx) + 8;
            a[0][1] += ls_product(sx, sy) + 4;
            a[1][1] += ls_product(sy, sy) + 8;
            bx[0] += ls_product(sx, dx) + 8;
            bx[1] += ls_product(sy, dx) + 4;
            by[0] += ls_product(sx, dy) + 4;
            by[1] += ls_product(sy, dy) + 8;
        }
    }
    let det = a[0][0] * a[1][1] - a[0][1] * a[0][1];
    let (shift, mut factor) = resolve_divisor(det)?;
    let mut shift = i64::from(shift) - i64::from(PREC);
    if shift < 0 {
        factor <<= -shift;
        shift = 0;
    }
    let shift = shift as u32;
    let one = 1i128 << PREC;
    let clamp = WARPEDMODEL_NONDIAGAFFINE_CLAMP as i128;
    let divide = |v: i128| round2_signed_wide(v * factor, shift);
    let nondiag = |v: i128| divide(v).clamp(-clamp + 1, clamp - 1);
    let diag = |v: i128| divide(v).clamp(one - clamp + 1, one + clamp - 1);
    let p2 = diag(a[1][1] * bx[0] - a[0][1] * bx[1]);
    let p3 = nondiag(-a[0][1] * bx[0] + a[0][0] * bx[1]);
    let p4 = nondiag(a[1][1] * by[0] - a[0][1] * by[1]);
    let p5 = diag(-a[0][1] * by[0] + a[0][0] * by[1]);
    let (mvx, mvy) = (i128::from(mv[1]), i128::from(mv[0]));
    let vx = mvx * (1 << (PREC - 3)) - (mid_x * (p2 - one) + mid_y * p3);
    let vy = mvy * (1 << (PREC - 3)) - (mid_x * p4 + mid_y * (p5 - one));
    let trans = WARPEDMODEL_TRANS_CLAMP as i128;
    let params = [
        vx.clamp(-trans, trans - 1),
        vy.clamp(-trans, trans - 1),
        p2,
        p3,
        p4,
        p5,
    ];
    Some(params.map(|p| p as i64))
}

/// The inputs of the block warp process (section 7.11.3.5) for a whole
/// block.
#[derive(Clone, Copy, Debug)]
pub struct WarpBlock {
    /// `warpParams`: `LocalWarpParams` or the reference's `gm_params`.
    pub params: [i64; 6],
    /// `x`: the column of the block's top left sample in the plane.
    pub x: usize,
    /// `y`: its row.
    pub y: usize,
    /// `w`: the width of the block, 8 to 128 samples.
    pub w: usize,
    /// `h`: its height, 8 to 128 samples.
    pub h: usize,
    /// `subX` of the plane.
    pub sub_x: bool,
    /// `subY` of the plane.
    pub sub_y: bool,
    /// `lastX`: the last column of the reference plane.
    pub last_x: usize,
    /// `lastY`: its last row.
    pub last_y: usize,
    /// `isCompound`, which selects the rounding of section 7.11.3.2.
    pub compound: bool,
}

/// Sets `pred[ i * w + j ]` to `pred[ i ][ j ]` of the block warp process
/// (section 7.11.3.5) from `reference`, for every 8x8 section `(i8, j8)`
/// of the block, with the rounding of section 7.11.3.2 for
/// `block.compound`, less [`COMPOUND_BIAS`] when it is compound. The samples read are clamped to `lastX` and `lastY`.
///
/// Returns `None`, writing nothing, when `warpParams` gives no valid
/// shear, `lastX` or `lastY` is outside `reference`, a side is not 8 to
/// 128 samples, or `pred` holds fewer than `w * h` samples.
pub fn block_warp<P: Pixel>(
    reference: &Plane<'_, P>,
    block: &WarpBlock,
    bit_depth: BitDepth,
    pred: &mut [i16],
) -> Option<()> {
    let WarpBlock {
        params,
        x,
        y,
        w,
        h,
        sub_x,
        sub_y,
        last_x,
        last_y,
        compound,
    } = *block;
    if !(8..=128).contains(&w)
        || !(8..=128).contains(&h)
        || !reference.holds(last_x, last_y, 1, 1)
        || pred.len() < w * h
    {
        return None;
    }
    let (round0, round1) = inter_rounds(bit_depth, compound);
    let warp = Warp {
        shear: setup_shear(&params)?,
        round0,
        round1,
        bias: if compound { COMPOUND_BIAS } else { 0 },
        last_x,
        last_y,
    };
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    let avx2 = Avx2::detect();
    let (sx_shift, sy_shift) = (u32::from(sub_x), u32::from(sub_y));
    let mask = (1i64 << PREC) - 1;
    for i8 in 0..=(h - 1) >> 3 {
        for j8 in 0..=(w - 1) >> 3 {
            let src_x = ((x + j8 * 8 + 4) << sx_shift) as i64;
            let src_y = ((y + i8 * 8 + 4) << sy_shift) as i64;
            let dst_x = params[2] * src_x + params[3] * src_y + params[0];
            let dst_y = params[4] * src_x + params[5] * src_y + params[1];
            let (x4, y4) = (dst_x >> sx_shift, dst_y >> sy_shift);
            let position = Position {
                ix4: x4 >> PREC,
                sx4: x4 & mask,
                iy4: y4 >> PREC,
                sy4: y4 & mask,
            };
            #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
            let values = match avx2 {
                Some(avx2) => avx2.warp(reference, &warp, &position)?,
                None => warp_8x8(reference, &warp, &position)?,
            };
            #[cfg(not(all(target_arch = "x86_64", not(feature = "scalar"))))]
            let values = warp_8x8(reference, &warp, &position)?;
            let cols = (w - j8 * 8).min(8);
            let rows = pred.chunks_mut(w).take(h).skip(i8 * 8);
            for (to, values) in rows.zip(&values) {
                let to = to.get_mut(j8 * 8..j8 * 8 + cols)?;
                to.copy_from_slice(values.get(..cols)?);
            }
        }
    }
    Some(())
}

/// What the 8 by 8 blocks of a warped prediction share.
pub(crate) struct Warp {
    pub(crate) shear: Shear,
    pub(crate) round0: u32,
    pub(crate) round1: u32,
    /// What the prediction is held less.
    pub(crate) bias: i64,
    pub(crate) last_x: usize,
    pub(crate) last_y: usize,
}

/// Where the block warp process reads an 8 by 8 block: `ix4`, `sx4`, `iy4`
/// and `sy4`.
pub(crate) struct Position {
    pub(crate) ix4: i64,
    pub(crate) sx4: i64,
    pub(crate) iy4: i64,
    pub(crate) sy4: i64,
}

/// `Warped_Filters[ offs ]` for the position `s`.
#[inline]
pub(crate) fn filter(s: i64) -> Option<[i8; 8]> {
    let offs = round2(s, WARPEDDIFF_PREC_BITS as u32) + WARPEDPIXEL_PREC_SHIFTS as i64;
    WARPED_FILTERS.get(usize::try_from(offs).ok()?).copied()
}

fn warp_8x8<P: Pixel>(
    reference: &Plane<'_, P>,
    warp: &Warp,
    position: &Position,
) -> Option<[[i16; 8]; 8]> {
    let Warp {
        shear,
        round0,
        round1,
        bias,
        last_x,
        last_y,
    } = warp;
    let clamp = |v: i64, last: usize| v.clamp(0, last as i64) as usize;
    let mut intermediate = [[0i64; 8]; 15];
    for (out, i1) in intermediate.iter_mut().zip(-7i64..8) {
        let row = clamp(position.iy4 + i1, *last_y);
        for (value, i2) in out.iter_mut().zip(-4i64..4) {
            let taps = filter(position.sx4 + shear.alpha * i2 + shear.beta * i1)?;
            let s: i64 = taps
                .iter()
                .zip(position.ix4 + i2 - 3..)
                .map(|(&k, x)| i64::from(k) * reference.at(clamp(x, *last_x), row))
                .sum();
            *value = round2(s, *round0);
        }
    }
    let mut pred = [[0i16; 8]; 8];
    for ((r, out), i1) in pred.iter_mut().enumerate().zip(-4i64..4) {
        let window = intermediate.get(r..r + 8)?;
        for ((c, value), i2) in out.iter_mut().enumerate().zip(-4i64..4) {
            let taps = filter(position.sy4 + shear.gamma * i2 + shear.delta * i1)?;
            let s: i64 = taps
                .iter()
                .zip(window)
                .map(|(&k, row)| i64::from(k) * row.get(c).copied().unwrap_or(0))
                .sum();
            *value = (round2(s, *round1) - bias) as i16;
        }
    }
    Some(pred)
}

/// `get_obmc_mask( length )` (section 7.11.3.9).
pub fn obmc_mask(length: usize) -> &'static [u8] {
    match length {
        2 => &OBMC_MASK_2,
        4 => &OBMC_MASK_4,
        8 => &OBMC_MASK_8,
        16 => &OBMC_MASK_16,
        _ => &OBMC_MASK_32,
    }
}

/// The overlap blending process (section 7.11.3.10): blends `Clip1(
/// obmcPred[ i ][ j ] )`, at `[ i * stride + j ]` of `pred`, into the `w`
/// by `h` samples of `plane` at `(x, y)` with the weight `mask[ i ]` of
/// its row, blending from above, or `mask[ j ]` of its column, from the
/// left.
///
/// Returns `None`, writing nothing, when the block is outside `plane`, `w`
/// is above `stride`, `pred` holds fewer than `h` rows, or `mask` holds
/// fewer weights than the rows or columns it weighs.
#[allow(clippy::too_many_arguments)]
pub fn overlap_blend<P: Pixel>(
    plane: &mut PlaneMut<'_, P>,
    (x, y): (usize, usize),
    (w, h): (usize, usize),
    pred: &[i16],
    stride: usize,
    mask: &[u8],
    from_left: bool,
    bit_depth: BitDepth,
) -> Option<()> {
    if !plane.holds(x, y, w, h)
        || w > stride
        || !holds_rows(pred.len(), w, h, stride)
        || mask.len() < if from_left { w } else { h }
    {
        return None;
    }
    if w == 0 || h == 0 {
        return Some(());
    }
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(avx2) = Avx2::detect() {
        let region = ((x, y), (w, h));
        avx2.overlap_blend(plane, region, pred, stride, mask, from_left, bit_depth);
        return Some(());
    }
    for i in 0..h {
        for j in 0..w {
            let m = i64::from(*mask.get(if from_left { j } else { i })?);
            let o = clip1(i64::from(*pred.get(i * stride + j)?), bit_depth);
            let v = round2(m * plane.at(x + j, y + i) + (64 - m) * o, 6);
            plane.put(x + j, y + i, P::clip(v, bit_depth));
        }
    }
    Some(())
}

#[cfg(test)]
mod tests;
