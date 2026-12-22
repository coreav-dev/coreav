//! The upscaling process of superres (section 7.16).

use crate::tables::{
    FILTER_BITS, SUPERRES_EXTRA_BITS, SUPERRES_FILTER_OFFSET, SUPERRES_FILTER_TAPS,
    SUPERRES_SCALE_BITS, SUPERRES_SCALE_MASK, UPSCALE_FILTER,
};
use crate::{BitDepth, Pixel, Plane, PlaneMut, clip1, round2};

/// The sizes of one plane's upscaling, in the plane's samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Upscale {
    /// `downscaledPlaneW`: `Round2( FrameWidth, subX )`.
    pub downscaled_w: usize,
    /// `upscaledPlaneW`: `Round2( UpscaledWidth, subX )`, above
    /// `downscaled_w`.
    pub upscaled_w: usize,
    /// `planeH`: `Round2( FrameHeight, subY )`.
    pub h: usize,
    /// `maxX + 1`: `(MiCols >> subX) * MI_SIZE`, the columns of `src` the
    /// filter reads.
    pub src_w: usize,
}

/// The upscaling process (section 7.16) of one plane: the first `h` rows of
/// `dst`, `upscaled_w` samples wide, from the first `src_w` columns of
/// `src`. Returns `None`, writing nothing, when `src` or `dst` does not
/// hold them or `upscaled_w` is not above `downscaled_w`.
pub fn superres_upscale<P: Pixel>(
    src: Plane<'_, P>,
    dst: &mut PlaneMut<'_, P>,
    size: Upscale,
    bit_depth: BitDepth,
) -> Option<()> {
    let Upscale {
        downscaled_w,
        upscaled_w,
        h,
        src_w,
    } = size;
    if upscaled_w <= downscaled_w
        || src_w == 0
        || !src.holds(0, 0, src_w, h)
        || !dst.holds(0, 0, upscaled_w, h)
    {
        return None;
    }
    let (down, up) = (downscaled_w as i64, upscaled_w as i64);
    let scale_bits = SUPERRES_SCALE_BITS as u32;
    let step_x = ((down << scale_bits) + up / 2) / up;
    let err = up * step_x - (down << scale_bits);
    let initial_subpel_x = ((-((up - down) << (scale_bits - 1)) + up / 2) / up
        + (1 << (SUPERRES_EXTRA_BITS - 1))
        - err / 2)
        & SUPERRES_SCALE_MASK as i64;
    let max_x = src_w as i64 - 1;
    for y in 0..h {
        for x in 0..upscaled_w {
            let src_x = -(1 << scale_bits) + initial_subpel_x + x as i64 * step_x;
            let src_x_px = src_x >> scale_bits;
            let src_x_subpel =
                ((src_x & SUPERRES_SCALE_MASK as i64) >> SUPERRES_EXTRA_BITS) as usize;
            let taps = UPSCALE_FILTER.get(src_x_subpel)?;
            let mut sum = 0;
            for (k, &tap) in taps.iter().enumerate().take(SUPERRES_FILTER_TAPS) {
                let sample_x =
                    (src_x_px + k as i64 - SUPERRES_FILTER_OFFSET as i64).clamp(0, max_x);
                sum += src.at(sample_x as usize, y) * i64::from(tap);
            }
            let v = clip1(round2(sum, FILTER_BITS as u32), bit_depth);
            dst.put(x, y, P::clip(v, bit_depth));
        }
    }
    Some(())
}

#[cfg(test)]
mod tests;
