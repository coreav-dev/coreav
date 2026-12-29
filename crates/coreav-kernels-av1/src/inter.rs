//! Block inter prediction (section 7.11.3.4) of a prediction from one
//! reference, with the rounding variables of 7.11.3.2.

use crate::compound::{COMPOUND_BIAS, inter_rounds};
#[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
use crate::simd::Avx2;
use crate::tables::SUBPEL_FILTERS;
use crate::{BitDepth, Pixel, Plane, PlaneMut, holds_rows, round2};

/// `interp_filter`: the interpolation filter of one direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterpFilter {
    /// `EIGHTTAP`.
    EightTap,
    /// `EIGHTTAP_SMOOTH`.
    EightTapSmooth,
    /// `EIGHTTAP_SHARP`.
    EightTapSharp,
    /// `BILINEAR`.
    Bilinear,
}

impl InterpFilter {
    /// The first index of `Subpel_Filters` for a block side of `n` samples.
    pub(crate) fn kernel(self, n: usize) -> usize {
        match self {
            InterpFilter::EightTap | InterpFilter::EightTapSharp if n <= 4 => 4,
            InterpFilter::EightTapSmooth if n <= 4 => 5,
            InterpFilter::EightTap => 0,
            InterpFilter::EightTapSmooth => 1,
            InterpFilter::EightTapSharp => 2,
            InterpFilter::Bilinear => 3,
        }
    }
}

/// The inputs of the block inter prediction process (section 7.11.3.4).
#[derive(Clone, Copy, Debug)]
pub struct InterBlock {
    /// `x`: the column of the block's top left sample in the reference
    /// plane, in units of 1/1024 sample.
    pub x: i64,
    /// `y`: its row, in the same units.
    pub y: i64,
    /// `xStep`: the distance between two columns of the prediction in the
    /// reference, in units of 1/1024 sample, 1 to 2048.
    pub x_step: i64,
    /// `yStep`: the same for rows.
    pub y_step: i64,
    /// `w`: the width of the block, 1 to 128 samples.
    pub w: usize,
    /// `h`: its height, 1 to 128 samples.
    pub h: usize,
    /// `lastX`: the last column of the reference plane.
    pub last_x: usize,
    /// `lastY`: its last row.
    pub last_y: usize,
    /// `InterpFilters[ candRow ][ candCol ]`: index 0 filters vertically,
    /// index 1 horizontally.
    pub filter: [InterpFilter; 2],
    /// `isCompound`, which selects the rounding of section 7.11.3.2.
    pub compound: bool,
}

/// Sets `pred[ i * w + j ]` to `pred[ i ][ j ]` of the block inter
/// prediction process (section 7.11.3.4) from `reference`, with the
/// `InterRound0` and `InterRound1` of section 7.11.3.2 for `block.compound`,
/// less [`COMPOUND_BIAS`] when it is compound.
/// The samples read are clamped to `lastX` and `lastY`.
///
/// Returns `None`, writing nothing, when `lastX` or `lastY` is outside
/// `reference`, a side is not 1 to 128 samples, a step is not 1 to 2048,
/// or `pred` holds fewer than `w * h` samples.
pub fn block_inter_prediction<P: Pixel>(
    reference: &Plane<'_, P>,
    block: &InterBlock,
    bit_depth: BitDepth,
    pred: &mut [i16],
) -> Option<()> {
    let InterBlock {
        x,
        y,
        x_step,
        y_step,
        w,
        h,
        last_x,
        last_y,
        filter,
        compound,
    } = *block;
    if !(1..=128).contains(&w)
        || !(1..=128).contains(&h)
        || !(1..=2048).contains(&x_step)
        || !(1..=2048).contains(&y_step)
        || !reference.holds(last_x, last_y, 1, 1)
        || pred.len() < w * h
    {
        return None;
    }
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let (1024, 1024, Some(avx2)) = (x_step, y_step, Avx2::detect()) {
        return avx2.block_inter_prediction(reference, block, bit_depth, pred);
    }
    let (round0, round1) = inter_rounds(bit_depth, compound);
    let intermediate_height = ((((h - 1) as i64 * y_step + (1 << 10) - 1) >> 10) + 8) as usize;
    let mut intermediate = vec![0i32; intermediate_height * w];
    let horizontal = SUBPEL_FILTERS.get(filter[1].kernel(w))?;
    let clamp = |v: i64, last: usize| v.clamp(0, last as i64) as usize;
    for r in 0..intermediate_height {
        let row = clamp((y >> 10) + r as i64 - 3, last_y);
        for c in 0..w {
            let p = x.saturating_add(x_step * c as i64);
            let taps = horizontal.get(((p >> 6) & 15) as usize)?;
            let s: i64 = taps
                .iter()
                .enumerate()
                .map(|(t, &k)| {
                    i64::from(k) * reference.at(clamp((p >> 10) + t as i64 - 3, last_x), row)
                })
                .sum();
            *intermediate.get_mut(r * w + c)? = round2(s, round0) as i32;
        }
    }
    let bias = if compound { COMPOUND_BIAS } else { 0 };
    let vertical = SUBPEL_FILTERS.get(filter[0].kernel(h))?;
    for r in 0..h {
        let p = (y & 1023) + y_step * r as i64;
        let taps = vertical.get(((p >> 6) & 15) as usize)?;
        let top = (p >> 10) as usize;
        for c in 0..w {
            let s: i64 = taps
                .iter()
                .enumerate()
                .map(|(t, &k)| {
                    i64::from(k)
                        * i64::from(intermediate.get((top + t) * w + c).copied().unwrap_or(0))
                })
                .sum();
            *pred.get_mut(r * w + c)? = (round2(s, round1) - bias) as i16;
        }
    }
    Some(())
}

/// Sets the `w` by `h` samples of `plane` at `(x, y)` to `Clip1( pred[ i ][
/// j ] )`, where `pred[ i ][ j ]` is `pred[ i * stride + j ]`: the output of
/// an inter prediction that is neither compound nor inter-intra (section
/// 7.11.3.1).
///
/// Returns `None`, writing nothing, when the block is outside `plane`,
/// `w` is above `stride`, or `pred` holds fewer than `h` rows.
#[allow(clippy::too_many_arguments)]
pub fn write_prediction<P: Pixel>(
    plane: &mut PlaneMut<'_, P>,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    pred: &[i16],
    stride: usize,
    bit_depth: BitDepth,
) -> Option<()> {
    if !plane.holds(x, y, w, h) || w > stride || !holds_rows(pred.len(), w, h, stride) {
        return None;
    }
    if w == 0 || h == 0 {
        return Some(());
    }
    #[cfg(all(target_arch = "x86_64", not(feature = "scalar")))]
    if let Some(avx2) = Avx2::detect() {
        avx2.write_prediction(plane, ((x, y), (w, h)), pred, stride, bit_depth);
        return Some(());
    }
    for i in 0..h {
        let source = pred.get(i * stride..i * stride + w)?;
        for (p, &v) in plane.row_mut(x, y + i, w).iter_mut().zip(source) {
            *p = P::clip(i64::from(v), bit_depth);
        }
    }
    Some(())
}

#[cfg(test)]
mod tests;
