//! The prediction of inter blocks: `compute_prediction( )` (5.11.33) and the
//! inter prediction process (7.11.3.1), with the motion vector scaling of
//! 7.11.3.3, the compound and inter-intra masks of 7.11.3.11 to 7.11.3.13,
//! the mask blend of 7.11.3.14 and the distance weights of 7.11.3.15,
//! around the kernels of `coreav-kernels-av1`.

use coreav_kernels_av1::{
    BitDepth, Blend, InterBlock, InterIntraMode, InterpFilter, Mask, Pixel, block_inter_prediction,
    difference_weight_mask, distance_weights, inter_intra_mask, wedge_mask, write_compound,
    write_inter_intra, write_prediction,
};

use crate::error::{Error, Result};
use crate::frame::get_relative_dist;
use crate::parser::FrameSamples;
use crate::recon::{Planes, Samples, inter, motion_vector_scaling};
use crate::symbol::Symbols;
use crate::tables::{
    COMPOUND_DIFFWTD, COMPOUND_DISTANCE, COMPOUND_INTRA, COMPOUND_WEDGE, GLOBAL_GLOBALMV, GLOBALMV,
    II_DC_PRED, II_H_PRED, II_V_PRED, INTRA_FRAME, MI_SIZE, NUM_4X4_BLOCKS_HIGH,
    NUM_4X4_BLOCKS_WIDE, SIMPLE, TRANSLATION,
};
use crate::tile::{Block, Tile, at, block_height, block_width};

/// The interpolation filter `InterpFilters` holds.
fn interp_filter(value: u8) -> InterpFilter {
    match value {
        0 => InterpFilter::EightTap,
        1 => InterpFilter::EightTapSmooth,
        2 => InterpFilter::EightTapSharp,
        _ => InterpFilter::Bilinear,
    }
}

/// The intra mode of an inter-intra block's mask, from `interintra_mode`.
fn inter_intra_mode(value: usize) -> InterIntraMode {
    match value {
        II_DC_PRED => InterIntraMode::Dc,
        II_V_PRED => InterIntraMode::V,
        II_H_PRED => InterIntraMode::H,
        _ => InterIntraMode::Smooth,
    }
}

/// The errors of predictions that the decoder's own bounds give: none of
/// them follows from a stream.
pub(crate) const MASK_ERROR: Error =
    Error::Invalid("a compound or inter-intra mask is outside its block");
pub(crate) const READ_ERROR: Error =
    Error::Invalid("an inter prediction reads samples outside its reference");
pub(crate) const WRITE_ERROR: Error =
    Error::Invalid("an inter prediction writes samples outside the frame");

impl<S: Symbols> Tile<'_, S> {
    /// `compute_prediction( )` (5.11.33): the inter prediction of each plane
    /// of an inter block, in pieces whose motion vectors are those of the
    /// luma blocks they cover where a chroma block covers several and none
    /// is intra, after the intra prediction of an inter-intra block. Once
    /// the frame is unpredicted, nothing more of it is predicted: a block
    /// whose luma needs warp may have chroma blocks too small for it, which
    /// would blend by a mask its luma never made.
    pub(crate) fn compute_prediction(&mut self, b: &Block) -> Result<()> {
        if !b.is_inter || self.blocks.unpredicted {
            return Ok(());
        }
        #[cfg(test)]
        if b.use_intrabc {
            crate::tile::tests::coverage::intrabc();
        }
        let inter_intra = b.ref_frame[1] == INTRA_FRAME as i8;
        for plane in 0..if b.has_chroma { 3 } else { 1 } {
            let plane_sz = self.residual_size(b.mi_size, plane);
            let num4x4_w = usize::from(at(&NUM_4X4_BLOCKS_WIDE, plane_sz));
            let num4x4_h = usize::from(at(&NUM_4X4_BLOCKS_HIGH, plane_sz));
            let (sub_x, sub_y) = self.subsampling(plane);
            let base_x = (b.mi_col >> sub_x) * MI_SIZE;
            let base_y = (b.mi_row >> sub_y) * MI_SIZE;
            let mut cand_row = (b.mi_row >> sub_y) << sub_y;
            let mut cand_col = (b.mi_col >> sub_x) << sub_x;
            if inter_intra {
                self.predict_inter_intra_intra(b, plane, (base_x, base_y), (num4x4_w, num4x4_h))?;
            }
            let mut pred_w = block_width(b.mi_size) >> sub_x;
            let mut pred_h = block_height(b.mi_size) >> sub_y;
            let some_use_intra = (0..num4x4_h << sub_y).any(|r| {
                (0..num4x4_w << sub_x).any(|c| {
                    self.blocks.mi(cand_row + r, cand_col + c).ref_frame[0] == INTRA_FRAME as i8
                })
            });
            if some_use_intra {
                pred_w = num4x4_w * 4;
                pred_h = num4x4_h * 4;
                cand_row = b.mi_row;
                cand_col = b.mi_col;
            }
            for (r, y) in (0..num4x4_h * 4).step_by(pred_h.max(1)).enumerate() {
                for (c, x) in (0..num4x4_w * 4).step_by(pred_w.max(1)).enumerate() {
                    let at = (base_x + x, base_y + y);
                    self.predict_inter(
                        b,
                        plane,
                        at,
                        (pred_w, pred_h),
                        (cand_row + r, cand_col + c),
                    )?;
                }
            }
            if self.blocks.unpredicted {
                return Ok(());
            }
        }
        Ok(())
    }

    /// `predict_inter( plane, x, y, w, h, candRow, candCol )` (7.11.3.1)
    /// of a prediction from one or two references without warp or OBMC. A
    /// block that needs one of those, or whose references' samples are not
    /// final, sets `unpredicted` instead.
    fn predict_inter(
        &mut self,
        b: &Block,
        plane: usize,
        (x, y): (usize, usize),
        (w, h): (usize, usize),
        (cand_row, cand_col): (usize, usize),
    ) -> Result<()> {
        let mi = self.blocks.mi(cand_row, cand_col);
        let is_compound = mi.ref_frame[1] > INTRA_FRAME as i8;
        let inter_intra = b.ref_frame[1] == INTRA_FRAME as i8;
        let lists = if is_compound { 2 } else { 1 };
        let warped = mi.ref_frame.iter().take(lists).any(|&ref_frame| {
            (b.y_mode == GLOBALMV || b.y_mode == GLOBAL_GLOBALMV)
                && usize::try_from(ref_frame)
                    .is_ok_and(|r| usize::from(at(&self.hdr.gm_type, r)) > TRANSLATION)
                && w >= 8
                && h >= 8
                && !self.hdr.force_integer_mv
                && !self.is_scaled(ref_frame)
        });
        if b.motion_mode != SIMPLE || warped {
            self.blocks.unpredicted = true;
            return Ok(());
        }
        let (sub_x, sub_y) = self.subsampling(plane);
        let size = &self.hdr.size;
        let frame = (i64::from(size.frame_width), i64::from(size.frame_height));
        let filter = mi.interp_filter.map(interp_filter);
        let bit_depth = self.bit_depth()?;
        if b.use_intrabc {
            let (start_x, start_y, x_step, y_step) = motion_vector_scaling(
                frame,
                (i64::from(size.upscaled_width), i64::from(size.frame_height)),
                (sub_x, sub_y),
                (x, y),
                mi.mv_at(0),
            );
            let block = InterBlock {
                x: start_x,
                y: start_y,
                x_step,
                y_step,
                w,
                h,
                last_x: ((self.mi_cols * MI_SIZE + sub_x) >> sub_x).saturating_sub(1),
                last_y: ((self.mi_rows * MI_SIZE + sub_y) >> sub_y).saturating_sub(1),
                filter,
                compound: false,
            };
            let done = match &mut *self.samples {
                Samples::Eight(planes) => inter(planes, plane, x, y, &block, bit_depth),
                Samples::High(planes) => inter(planes, plane, x, y, &block, bit_depth),
            };
            return done.ok_or(Error::Invalid(
                "an intra block copy reads or writes samples outside the frame",
            ));
        }
        let mut preds = [Vec::new(), Vec::new()];
        for (list, pred) in preds.iter_mut().enumerate().take(lists) {
            let ref_frame = at(&mi.ref_frame, list);
            let reference = self.refs.get(ref_frame).ok_or(Error::Invalid(
                "an inter block's reference frame is not a reference",
            ))?;
            if reference.stored.state != FrameSamples::Final {
                self.blocks.unpredicted = true;
                return Ok(());
            }
            #[cfg(test)]
            crate::tile::tests::coverage::inter_prediction(
                mi.interp_filter,
                self.is_scaled(ref_frame),
            );
            let slot = &reference.slot;
            let (start_x, start_y, x_step, y_step) = motion_vector_scaling(
                frame,
                (i64::from(slot.upscaled_width), i64::from(slot.frame_height)),
                (sub_x, sub_y),
                (x, y),
                mi.mv_at(list),
            );
            let block = InterBlock {
                x: start_x,
                y: start_y,
                x_step,
                y_step,
                w,
                h,
                last_x: ((slot.upscaled_width as usize + sub_x) >> sub_x).saturating_sub(1),
                last_y: ((slot.frame_height as usize + sub_y) >> sub_y).saturating_sub(1),
                filter,
                compound: is_compound,
            };
            *pred = vec![0; w * h];
            let done = match (&*self.samples, &*reference.stored.samples) {
                (Samples::Eight(_), Samples::Eight(from)) => {
                    prediction(from, plane, &block, bit_depth, pred)
                }
                (Samples::High(_), Samples::High(from)) => {
                    prediction(from, plane, &block, bit_depth, pred)
                }
                _ => None,
            };
            done.ok_or(READ_ERROR)?;
        }
        let preds = &preds;
        if !is_compound && !inter_intra {
            let done = match &mut *self.samples {
                Samples::Eight(planes) => {
                    write_single(planes, plane, (x, y), (w, h), &preds[0], bit_depth)
                }
                Samples::High(planes) => {
                    write_single(planes, plane, (x, y), (w, h), &preds[0], bit_depth)
                }
            };
            return done.ok_or(WRITE_ERROR);
        }
        #[cfg(test)]
        if plane == 0 {
            crate::tile::tests::coverage::blend(
                b.compound_type,
                inter_intra.then_some(b.interintra_mode),
                b.skip_mode,
            );
        }
        self.prepare_mask(b, plane, (w, h), preds, bit_depth)?;
        let blend = match b.compound_type {
            COMPOUND_WEDGE | COMPOUND_DIFFWTD => None,
            COMPOUND_DISTANCE => {
                let dist = |list: usize| {
                    let ref_frame = usize::try_from(at(&mi.ref_frame, list)).unwrap_or(0);
                    let hint = at(&self.hdr.order_hints, ref_frame);
                    get_relative_dist(self.seq, hint, self.hdr.order_hint).unsigned_abs()
                };
                let (fwd, bck) = distance_weights(dist(0), dist(1));
                Some(Blend::Distance { fwd, bck })
            }
            _ => Some(Blend::Average),
        };
        let mask = Mask {
            weights: &self.mask,
            stride: self.mask_stride,
            sub_x: sub_x == 1 && b.compound_type != COMPOUND_INTRA,
            sub_y: sub_y == 1 && b.compound_type != COMPOUND_INTRA,
        };
        let blend = (!inter_intra).then(|| blend.unwrap_or(Blend::Mask(&mask)));
        let done = match &mut *self.samples {
            Samples::Eight(planes) => blend_into(
                planes,
                plane,
                (x, y),
                (w, h),
                preds,
                blend,
                &mask,
                bit_depth,
            ),
            Samples::High(planes) => blend_into(
                planes,
                plane,
                (x, y),
                (w, h),
                preds,
                blend,
                &mask,
                bit_depth,
            ),
        };
        done.ok_or(WRITE_ERROR)
    }

    /// `Mask` for `plane` of the block `b`: the geometric mask (7.11.3.11) and
    /// the difference weight mask (7.11.3.12) at the luma plane, which the
    /// chroma planes read, and the intra mode variant mask (7.11.3.13) of
    /// each plane.
    fn prepare_mask(
        &mut self,
        b: &Block,
        plane: usize,
        (w, h): (usize, usize),
        preds: &[Vec<i32>; 2],
        bit_depth: BitDepth,
    ) -> Result<()> {
        let done = match b.compound_type {
            COMPOUND_WEDGE if plane == 0 => {
                self.mask_stride = block_width(b.mi_size);
                wedge_mask(
                    block_width(b.mi_size),
                    block_height(b.mi_size),
                    b.wedge_index,
                    b.wedge_sign,
                    &mut self.mask,
                )
            }
            COMPOUND_INTRA => {
                self.mask_stride = w;
                inter_intra_mask(inter_intra_mode(b.interintra_mode), w, h, &mut self.mask)
            }
            COMPOUND_DIFFWTD if plane == 0 => {
                self.mask_stride = w;
                difference_weight_mask(
                    [&preds[0], &preds[1]],
                    w,
                    h,
                    w,
                    b.mask_type == 1,
                    bit_depth,
                    &mut self.mask,
                )
            }
            _ => Some(()),
        };
        done.ok_or(MASK_ERROR)
    }
}

/// Sets `pred` to the block inter prediction (7.11.3.4) of `block` from
/// `plane` of `from`.
fn prediction<P: Pixel>(
    from: &Planes<P>,
    plane: usize,
    block: &InterBlock,
    bit_depth: BitDepth,
    pred: &mut [i32],
) -> Option<()> {
    let (w, h) = from.size(plane)?;
    block_inter_prediction(&from.plane(plane, w, h)?, block, bit_depth, pred)
}

/// The part of a `w` by `h` block at `(x, y)` inside `plane` of `planes`.
fn visible<P: Pixel>(
    planes: &Planes<P>,
    plane: usize,
    (x, y): (usize, usize),
    (w, h): (usize, usize),
) -> Option<(usize, usize)> {
    let (width, height) = planes.size(plane)?;
    Some((w.min(width.checked_sub(x)?), h.min(height.checked_sub(y)?)))
}

/// Writes `Clip1( pred )` of a prediction that is neither compound nor
/// inter-intra into `plane` of `planes` at `(x, y)`, up to the plane's
/// edges.
fn write_single<P: Pixel>(
    planes: &mut Planes<P>,
    plane: usize,
    (x, y): (usize, usize),
    (w, h): (usize, usize),
    pred: &[i32],
    bit_depth: BitDepth,
) -> Option<()> {
    let (vw, vh) = visible(planes, plane, (x, y), (w, h))?;
    write_prediction(
        &mut planes.plane_mut(plane)?,
        x,
        y,
        vw,
        vh,
        pred,
        w,
        bit_depth,
    )
}

/// Writes a compound prediction blended by `blend`, or with `blend` None an
/// inter-intra one blended by `mask`, into `plane` of `planes` at `(x, y)`,
/// up to the plane's edges.
#[allow(clippy::too_many_arguments)]
fn blend_into<P: Pixel>(
    planes: &mut Planes<P>,
    plane: usize,
    (x, y): (usize, usize),
    (w, h): (usize, usize),
    preds: &[Vec<i32>; 2],
    blend: Option<Blend<'_>>,
    mask: &Mask<'_>,
    bit_depth: BitDepth,
) -> Option<()> {
    let (vw, vh) = visible(planes, plane, (x, y), (w, h))?;
    let mut samples = planes.plane_mut(plane)?;
    match blend {
        Some(blend) => write_compound(
            &mut samples,
            x,
            y,
            vw,
            vh,
            [&preds[0], &preds[1]],
            w,
            blend,
            bit_depth,
        ),
        None => write_inter_intra(&mut samples, x, y, vw, vh, &preds[0], w, mask, bit_depth),
    }
}
